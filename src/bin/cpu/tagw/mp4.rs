//! MP4 / M4A / M4B tags: the iTunes item list in moov.udta.meta(hdlr mdir).ilst. Only the items the edit names are
//! rebuilt; every other item (----:com.apple.iTunes freeform ReplayGain and iTunNORM, cpil, tmpo…) is copied byte
//! for byte, and so is everything outside the ilst. When moov changes size the change goes into padding if it can
//! (a 'free' box inside meta, or one next to moov), so only the moov region is rewritten in place and no audio moves.
//! Otherwise the whole file is rewritten through a temporary file with fresh padding after moov, and if moov sits
//! before the audio every chunk offset (stco / co64) in every trak is shifted by the change.
use super::Edit;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

/// Padding left after moov when the whole file has to be rewritten anyway, so the next edits fit in place.
const PAD: usize = 4096;
/// hdlr for a new meta box: the iTunes metadata handler ('mdir', made by 'appl'), empty name.
const HDLR: [u8; 33] = [0, 0, 0, 33, b'h', b'd', b'l', b'r', 0, 0, 0, 0, 0, 0, 0, 0, b'm', b'd', b'i', b'r', b'a', b'p', b'p', b'l', 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// A box inside a buffer: header start, payload start, end.
#[derive(Clone, Copy, Debug)]
struct Bx { kind: [u8; 4], at: usize, body: usize, end: usize }

fn be32(b: &[u8], o: usize) -> u32 { b.get(o..o + 4).map_or(0, |s| u32::from_be_bytes(s.try_into().unwrap())) }
fn be64(b: &[u8], o: usize) -> u64 { b.get(o..o + 8).map_or(0, |s| u64::from_be_bytes(s.try_into().unwrap())) }

/// The boxes in b[from..to]. Stops at anything that isn't a box (QuickTime's 4-byte udta terminator, junk), which
/// callers keep as it is.
fn kids(b: &[u8], from: usize, to: usize) -> Vec<Bx> {
    let mut v = Vec::new();
    let mut at = from;
    while at + 8 <= to {
        let mut size = be32(b, at) as u64;
        let mut hdr = 8;
        if size == 1 { if at + 16 > to { break; } size = be64(b, at + 8); hdr = 16; }
        if size == 0 { size = (to - at) as u64; }
        if size < hdr as u64 || size > (to - at) as u64 { break; }
        v.push(Bx { kind: b[at + 4..at + 8].try_into().unwrap(), at, body: at + hdr, end: at + size as usize });
        at += size as usize;
    }
    v
}
fn find(b: &[u8], in_: Bx, kind: &[u8; 4]) -> Option<Bx> { kids(b, in_.body, in_.end).into_iter().find(|x| &x.kind == kind) }

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let n = body.len() as u64 + 8;
    let mut v = Vec::with_capacity(n as usize + 8);
    if n > u32::MAX as u64 { v.extend(1u32.to_be_bytes()); v.extend(kind); v.extend((n + 8).to_be_bytes()); } else { v.extend((n as u32).to_be_bytes()); v.extend(kind); }
    v.extend(body);
    v
}
fn free(n: usize) -> Vec<u8> { boxed(b"free", &vec![0; n - 8]) }
/// A free box of n bytes can be written when it is at least a header, or nothing at all.
fn fits(n: i64) -> bool { n == 0 || n >= 8 }
fn pad(n: i64) -> Vec<u8> { if n == 0 { Vec::new() } else { free(n as usize) } }

/// A data box: type (1 UTF-8, 0 binary, 13 JPEG, 14 PNG, 27 BMP), a zero locale, the value.
fn data(ty: u32, v: &[u8]) -> Vec<u8> { boxed(b"data", &[&ty.to_be_bytes()[..], &[0; 4], v].concat()) }

/// Adds d to the size of the box whose header starts at `at` (32- or 64-bit; a size-0 "to the end" box stays 0).
fn grow(b: &mut [u8], at: usize, d: i64) -> Result<(), String> {
    match be32(b, at) {
        0 => {}
        1 => { let n = (be64(b, at + 8) as i64 + d) as u64; b[at + 8..at + 16].copy_from_slice(&n.to_be_bytes()); }
        s => {
            let n = s as i64 + d;
            if !(8..=u32::MAX as i64).contains(&n) { return Err("the tags would make a box larger than 4 GB".into()); }
            b[at..at + 4].copy_from_slice(&(n as u32).to_be_bytes());
        }
    }
    Ok(())
}
/// Replaces b[r] with `with`, fixing the sizes of the boxes (by header offset, all before r) that hold it.
fn splice(b: &mut Vec<u8>, r: Range<usize>, with: &[u8], parents: &[usize]) -> Result<(), String> {
    let d = with.len() as i64 - r.len() as i64;
    for &p in parents { grow(b, p, d)?; }
    b.splice(r, with.iter().copied());
    Ok(())
}

/// Where the tags live in a moov buffer (moov's header at 0): udta, the iTunes meta in it, where meta's children
/// start (meta is a full box in MP4, a plain one in QuickTime files), and its ilst.
struct Spot { moov: Bx, udta: Option<Bx>, meta: Option<(Bx, usize)>, ilst: Option<Bx> }
fn locate(mv: &[u8]) -> Spot {
    let moov = kids(mv, 0, mv.len())[0];
    let udta = find(mv, moov, b"udta");
    // a udta can hold other meta boxes (an ID3 one in 3GP files); the tags go in the one with the mdir handler
    let meta = udta.and_then(|u| kids(mv, u.body, u.end).into_iter().filter(|m| &m.kind == b"meta").find_map(|m| {
        let plain = kids(mv, m.body, m.end).iter().any(|x| &x.kind == b"hdlr" || &x.kind == b"ilst");
        let k = if plain { m.body } else { m.body + 4 };
        let ks = kids(mv, k, m.end);
        let mdir = ks.iter().any(|x| &x.kind == b"ilst" || (&x.kind == b"hdlr" && mv.get(x.body + 8..x.body + 12) == Some(b"mdir")));
        mdir.then_some((m, k))
    }));
    let ilst = meta.and_then(|(m, k)| kids(mv, k, m.end).into_iter().find(|x| &x.kind == b"ilst"));
    Spot { moov, udta, meta, ilst }
}

fn cover_type(img: &[u8]) -> u32 {
    if img.starts_with(b"\x89PNG") { 14 } else if img.starts_with(b"BM") { 27 } else { 13 }
}

/// The ilst payload after the edit: the old items in their order, the named ones replaced where they stood (new
/// ones appended), anything unparseable at the end kept.
fn edit_items(old: &[u8], e: &Edit) -> Vec<u8> {
    let items = kids(old, 0, old.len());
    let tail = &old[items.last().map_or(0, |x| x.end)..];
    let mut out: Vec<([u8; 4], Vec<u8>)> = items.iter().map(|x| (x.kind, old[x.at..x.end].to_vec())).collect();
    let mut set = |kinds: &[&[u8; 4]], new: Option<Vec<u8>>| {
        let pos = out.iter().position(|x| kinds.contains(&&x.0));
        out.retain(|x| !kinds.contains(&&x.0));
        if let Some(n) = new { out.insert(pos.unwrap_or(out.len()), (n[4..8].try_into().unwrap(), n)); }
    };
    let text = [(b"\xa9nam", &e.title), (b"\xa9ART", &e.artist), (b"\xa9alb", &e.album), (b"aART", &e.album_artist), (b"\xa9day", &e.year),
        (b"\xa9wrt", &e.composer), (b"\xa9cmt", &e.comment)];
    for (k, v) in text {
        if let Some(v) = v { set(&[k], (!v.is_empty()).then(|| boxed(k, &data(1, v.as_bytes())))); }
    }
    // a numeric gnre (an ID3v1 genre index) would contradict the new text genre
    if let Some(g) = &e.genre { set(&[b"\xa9gen", b"gnre"], (!g.is_empty()).then(|| boxed(b"\xa9gen", &data(1, g.as_bytes())))); }
    let num = |n: u32| (n.min(65535) as u16).to_be_bytes();
    // iTunes' layouts: trkn is 8 bytes (0, number, total, 0), disk 6 (0, number, total)
    if let Some((n, t)) = e.track { set(&[b"trkn"], ((n, t) != (0, 0)).then(|| boxed(b"trkn", &data(0, &[&[0, 0][..], &num(n), &num(t), &[0, 0]].concat())))); }
    if let Some((n, t)) = e.disc { set(&[b"disk"], ((n, t) != (0, 0)).then(|| boxed(b"disk", &data(0, &[&[0, 0][..], &num(n), &num(t)].concat())))); }
    match &e.cover {
        Some(Some(img)) => {
            // the front cover is covr's first image; any further images stay behind it
            let rest: Vec<u8> = items.iter().find(|x| &x.kind == b"covr").map(|c| {
                let ds = kids(old, c.body, c.end);
                let first = ds.iter().position(|d| &d.kind == b"data");
                ds.iter().enumerate().filter(|(i, _)| Some(*i) != first).flat_map(|(_, d)| old[d.at..d.end].to_vec()).collect()
            }).unwrap_or_default();
            set(&[b"covr"], Some(boxed(b"covr", &[data(cover_type(img), img), rest].concat())));
        }
        Some(None) => set(&[b"covr"], None),
        None => {}
    }
    let mut v: Vec<u8> = out.into_iter().flat_map(|x| x.1).collect();
    v.extend(tail);
    v
}

/// The edited moov (header included), or None when the edit changes nothing.
fn edit_moov(mv: &[u8], e: &Edit) -> Result<Option<Vec<u8>>, String> {
    let s = locate(mv);
    let old = s.ilst.map_or(&[][..], |l| &mv[l.body..l.end]);
    let new = edit_items(old, e);
    if new == old { return Ok(None); }
    let mut b = mv.to_vec();
    let ilst = boxed(b"ilst", &new);
    let end_of = |bx: Bx, from: usize| kids(mv, from, bx.end).last().map_or(from, |x| x.end); // before any trailing junk
    match (s.udta, s.meta, s.ilst) {
        (Some(u), Some((m, _)), Some(l)) => splice(&mut b, l.body..l.end, &new, &[s.moov.at, u.at, m.at, l.at])?,
        (Some(u), Some((m, k)), None) => {
            let hdlr = kids(mv, k, m.end).into_iter().find(|x| &x.kind == b"hdlr");
            let at = hdlr.map_or(k, |h| h.end);
            let with = if hdlr.is_some() { ilst } else { [&HDLR[..], &ilst].concat() };
            splice(&mut b, at..at, &with, &[s.moov.at, u.at, m.at])?
        }
        (Some(u), None, _) => {
            let at = end_of(u, u.body);
            splice(&mut b, at..at, &boxed(b"meta", &[&[0; 4][..], &HDLR, &ilst].concat()), &[s.moov.at, u.at])?
        }
        (None, _, _) => {
            let at = end_of(s.moov, s.moov.body);
            splice(&mut b, at..at, &boxed(b"udta", &boxed(b"meta", &[&[0; 4][..], &HDLR, &ilst].concat())), &[s.moov.at])?
        }
    }
    // padding inside meta (where iTunes and mutagen keep it) takes up the change, so moov keeps its size
    let d = b.len() as i64 - mv.len() as i64;
    let s = locate(&b);
    if let (Some(u), Some((m, k))) = (s.udta, s.meta) {
        if let Some(f) = kids(&b, k, m.end).into_iter().find(|x| &x.kind == b"free" || &x.kind == b"skip") {
            let n = (f.end - f.at) as i64 - d;
            if d != 0 && fits(n) { splice(&mut b, f.at..f.end, &pad(n), &[s.moov.at, u.at, m.at])?; }
        }
    }
    Ok(Some(b))
}

/// Shifts every chunk offset at or past `from` (the data after the old moov) by d, in every trak.
fn shift_offsets(mv: &mut [u8], from: u64, d: i64) -> Result<(), String> {
    if d == 0 { return Ok(()); }
    let moov = kids(mv, 0, mv.len())[0];
    for t in kids(mv, moov.body, moov.end).into_iter().filter(|x| &x.kind == b"trak") {
        let Some(stbl) = find(mv, t, b"mdia").and_then(|x| find(mv, x, b"minf")).and_then(|x| find(mv, x, b"stbl")) else { continue };
        for c in kids(mv, stbl.body, stbl.end) {
            let w = match &c.kind { b"stco" => 4, b"co64" => 8, _ => continue };
            let n = be32(mv, c.body + 4) as usize;
            if c.body + 8 + n * w > c.end { return Err("the file's chunk offset table is broken".into()); }
            for i in 0..n {
                let o = c.body + 8 + i * w;
                let v = if w == 4 { be32(mv, o) as u64 } else { be64(mv, o) };
                if v < from { continue; }
                let nv = v as i64 + d;
                if w == 8 { mv[o..o + 8].copy_from_slice(&(nv as u64).to_be_bytes()); }
                else if (0..=u32::MAX as i64).contains(&nv) { mv[o..o + 4].copy_from_slice(&(nv as u32).to_be_bytes()); }
                else { return Err("the audio would move past 4 GB (32-bit chunk offsets)".into()); }
            }
        }
    }
    Ok(())
}

/// The top-level boxes: (type, start, end). Errors when the file doesn't look like an MP4.
fn top_boxes(f: &mut File, end: u64) -> Result<Vec<([u8; 4], u64, u64)>, String> {
    let bad = || "not an MP4 file".to_string();
    let mut v = Vec::new();
    let mut at = 0u64;
    while at + 8 <= end {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(at)).and_then(|_| f.read_exact(&mut h[..8])).map_err(|_| bad())?;
        let mut size = be32(&h, 0) as u64;
        let kind: [u8; 4] = h[4..8].try_into().unwrap();
        let mut hdr = 8;
        if size == 1 { f.read_exact(&mut h[8..16]).map_err(|_| bad())?; size = be64(&h, 8); hdr = 16; }
        if size == 0 { size = end - at; }
        if v.is_empty() && !matches!(&kind, b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot" | b"uuid") { return Err(bad()); }
        if size < hdr { return Err(bad()); }
        // a cut-off last box (an unfinished download's mdat) is copied as it is
        v.push((kind, at, (at + size).min(end)));
        at += size;
    }
    Ok(v)
}

fn keep_mtime(path: &Path, t: Option<std::time::SystemTime>) {
    if let Some(t) = t { if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) { let _ = f.set_modified(t); } }
}

pub fn write(path: &Path, e: &Edit) -> Result<(), String> {
    let mut f = File::open(path).map_err(|x| format!("couldn't open the file: {x}"))?;
    let end = f.metadata().map_err(|x| x.to_string())?.len();
    let top = top_boxes(&mut f, end)?;
    let mi = top.iter().position(|x| &x.0 == b"moov").ok_or("the file has no moov box")?;
    let (ms, me) = (top[mi].1, top[mi].2);
    if me - ms > 512 << 20 { return Err("the file's moov box is too large".into()); }
    let mut mv = vec![0u8; (me - ms) as usize];
    f.seek(SeekFrom::Start(ms)).and_then(|_| f.read_exact(&mut mv)).map_err(|x| format!("couldn't read the file: {x}"))?;
    // a moov sized "to the end of the file" gets its real size, so padding can follow it
    if be32(&mv, 0) == 0 { let n = mv.len() as u32; mv[..4].copy_from_slice(&n.to_be_bytes()); }
    if kids(&mv, 0, mv.len()).is_empty() { return Err("the file's moov box is cut off".into()); }
    let Some(mut new) = edit_moov(&mv, e)? else { return Ok(()) };
    let d = new.len() as i64 - mv.len() as i64;
    let mtime = f.metadata().and_then(|m| m.modified()).ok();
    let is_free = |i: usize| top.get(i).filter(|x| &x.0 == b"free" || &x.0 == b"skip").map(|x| (x.1, (x.2 - x.1) as i64));
    // in place when the file keeps its size: a free box next to moov takes up the change, or a shrunk moov leaves one
    let region = if d == 0 { Some((ms, new.clone())) }
        else if let Some((_, n)) = is_free(mi + 1).filter(|x| fits(x.1 - d)) { Some((ms, [new.clone(), pad(n - d)].concat())) }
        else if let Some((at, n)) = mi.checked_sub(1).and_then(is_free).filter(|x| fits(x.1 - d)) { Some((at, [pad(n - d), new.clone()].concat())) }
        else if d <= -8 { Some((ms, [new.clone(), free(-d as usize)].concat())) }
        else { None };
    drop(f);
    if let Some((at, bytes)) = region {
        let mut w = std::fs::OpenOptions::new().write(true).open(path).map_err(|x| format!("couldn't write the file: {x}"))?;
        w.seek(SeekFrom::Start(at)).and_then(|_| w.write_all(&bytes)).and_then(|_| w.sync_all()).map_err(|x| format!("couldn't write the file: {x}"))?;
        drop(w);
        keep_mtime(path, mtime);
        return Ok(());
    }
    // rewrite: moov and fresh padding replace moov and any (too small) free box after it
    let re = is_free(mi + 1).map_or(me, |(at, n)| at + n as u64);
    let shift = (new.len() + PAD) as i64 - (re - ms) as i64;
    if top[mi + 1..].iter().any(|x| &x.0 == b"moof" || &x.0 == b"mfra") { return Err("fragmented MP4 files can't be retagged".into()); }
    shift_offsets(&mut new, me, shift)?;
    let tmp = path.with_file_name(format!("{}.grovr-tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("tags")));
    let res = (|| -> std::io::Result<()> {
        let mut src = File::open(path)?;
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        std::io::copy(&mut (&mut src).take(ms), &mut w)?;
        w.write_all(&new)?;
        w.write_all(&free(PAD))?;
        src.seek(SeekFrom::Start(re))?;
        std::io::copy(&mut src, &mut w)?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()
    })();
    let check = res.map_err(|x| format!("couldn't write the file: {x}")).and_then(|_| {
        // read it back: the length, the box layout and the new moov must be what was meant
        let mut t = File::open(&tmp).map_err(|x| x.to_string())?;
        let len = t.metadata().map_err(|x| x.to_string())?.len();
        let tb = top_boxes(&mut t, len)?;
        let mut back = vec![0u8; new.len()];
        t.seek(SeekFrom::Start(ms)).and_then(|_| t.read_exact(&mut back)).map_err(|x| x.to_string())?;
        let ok = len as i64 == end as i64 + shift && tb.iter().any(|x| x.0 == *b"moov" && x.1 == ms) && back == new;
        if ok { Ok(()) } else { Err("the rewritten file didn't check out".into()) }
    });
    if let Err(x) = check { let _ = std::fs::remove_file(&tmp); return Err(x); }
    super::swap_in(path, &tmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> { boxed(kind, &[&[0; 4][..], body].concat()) }
    /// A small MP4: ftyp, moov (one trak whose stco/co64 points at 4 chunks in mdat), mdat; moov first or last.
    fn sample(moov_first: bool, co64: bool, extra_moov: &[u8], after_moov: &[u8]) -> Vec<u8> {
        let ftyp = boxed(b"ftyp", b"M4A \0\0\0\0M4A mp42isom");
        let audio: Vec<u8> = (0..4000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        let build = |base: u64| {
            let offs: Vec<u64> = (0..4).map(|i| base + 8 + i * 1000).collect();
            let table = if co64 { full(b"co64", &[&4u32.to_be_bytes()[..], &offs.iter().flat_map(|o| o.to_be_bytes()).collect::<Vec<_>>()].concat()) }
                else { full(b"stco", &[&4u32.to_be_bytes()[..], &offs.iter().flat_map(|o| (*o as u32).to_be_bytes()).collect::<Vec<_>>()].concat()) };
            let trak = boxed(b"trak", &boxed(b"mdia", &boxed(b"minf", &boxed(b"stbl", &table))));
            boxed(b"moov", &[full(b"mvhd", &[0; 96]), trak, extra_moov.to_vec()].concat())
        };
        let mdat = boxed(b"mdat", &audio);
        if moov_first {
            let n = build(0).len() + after_moov.len();
            [ftyp.clone(), build((ftyp.len() + n) as u64), after_moov.to_vec(), mdat].concat()
        } else { [ftyp.clone(), mdat, build(ftyp.len() as u64), after_moov.to_vec()].concat() }
    }
    /// (the ilst items by type and payload, the 4 chunks the offsets point at)
    fn read(b: &[u8]) -> (Vec<([u8; 4], Vec<u8>)>, Vec<Vec<u8>>) {
        let moov = kids(b, 0, b.len()).into_iter().find(|x| &x.kind == b"moov").unwrap();
        let mv = &b[moov.at..moov.end];
        let s = locate(mv);
        let items = s.ilst.map(|l| kids(mv, l.body, l.end).iter().map(|x| (x.kind, mv[x.body..x.end].to_vec())).collect()).unwrap_or_default();
        let t = find(mv, s.moov, b"trak").unwrap();
        let st = find(mv, find(mv, find(mv, find(mv, t, b"mdia").unwrap(), b"minf").unwrap(), b"stbl").unwrap(), b"stco");
        let offs: Vec<u64> = match st { Some(c) => (0..4).map(|i| be32(mv, c.body + 8 + 4 * i) as u64).collect(),
            None => { let s = find(mv, find(mv, find(mv, find(mv, t, b"mdia").unwrap(), b"minf").unwrap(), b"stbl").unwrap(), b"co64").unwrap(); (0..4).map(|i| be64(mv, s.body + 8 + 8 * i)).collect() } };
        (items, offs.iter().map(|&o| b[o as usize..o as usize + 1000].to_vec()).collect())
    }
    fn tmpfile(name: &str, b: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("grovr_mp4w_{}_{name}.m4a", std::process::id()));
        std::fs::write(&p, b).unwrap();
        p
    }
    fn text(items: &[([u8; 4], Vec<u8>)], k: &[u8; 4]) -> Option<String> {
        items.iter().find(|x| &x.0 == k).map(|x| String::from_utf8(x.1[16..].to_vec()).unwrap())
    }
    fn all() -> Edit {
        Edit { title: Some("夜に駆ける".into()), artist: Some("YOASOBI".into()), album: Some("THE BOOK".into()), album_artist: Some("YOASOBI".into()),
            year: Some("2021-01-06".into()), track: Some((3, 12)), disc: Some((1, 2)), genre: Some("J-Pop".into()), composer: Some("Ayase".into()),
            comment: Some("テスト\n2行目".into()), cover: Some(Some([&[0xFF, 0xD8, 0xFF][..], &vec![0x55; 300_000]].concat())) }
    }

    #[test]
    fn every_layout_keeps_the_audio() {
        let freeform = boxed(b"----", &[full(b"mean", b"com.apple.iTunes"), full(b"name", b"replaygain_track_gain"), data(1, b"-7.10 dB")].concat());
        let old = boxed(b"udta", &full(b"meta", &[&HDLR[..], &boxed(b"ilst", &[boxed(b"gnre", &data(0, &[0, 13])), freeform.clone(), boxed(b"\xa9nam", &data(1, b"old"))].concat())].concat()));
        for (first, co64, extra, after) in [(true, false, vec![], vec![]), (false, false, vec![], vec![]), (true, true, old.clone(), vec![]), (false, false, old.clone(), vec![]),
            (true, false, old.clone(), free(64)), (true, false, vec![], free(400_000)), (false, true, vec![], free(16))] {
            let b = sample(first, co64, &extra, &after);
            let (_, chunks) = read(&b);
            let p = tmpfile(&format!("{first}{co64}{}{}", extra.len(), after.len()), &b);
            write(&p, &all()).unwrap();
            let once = std::fs::read(&p).unwrap();
            let (items, c2) = read(&once);
            assert_eq!(c2, chunks);
            assert_eq!(text(&items, b"\xa9nam").unwrap(), "夜に駆ける");
            assert_eq!(text(&items, b"\xa9cmt").unwrap(), "テスト\n2行目");
            assert!(!items.iter().any(|x| &x.0 == b"gnre"));
            // the freeform item survives byte for byte, and the text genre takes the numeric one's place
            if !extra.is_empty() { assert!(items[1].0 == *b"----" && boxed(b"----", &items[1].1) == freeform && items[0].0 == *b"\xa9gen"); }
            assert_eq!(items.iter().find(|x| &x.0 == b"trkn").unwrap().1[16..], [0, 0, 0, 3, 0, 12, 0, 0]);
            // writing it again changes nothing
            write(&p, &all()).unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), once);
            // removing everything leaves only what the edit doesn't name
            let rm = Edit { title: Some("".into()), artist: Some("".into()), album: Some("".into()), album_artist: Some("".into()), year: Some("".into()),
                track: Some((0, 0)), disc: Some((0, 0)), genre: Some("".into()), composer: Some("".into()), comment: Some("".into()), cover: Some(None) };
            write(&p, &rm).unwrap();
            let (items, c3) = read(&std::fs::read(&p).unwrap());
            assert_eq!(c3, chunks);
            assert_eq!(items.len(), if extra.is_empty() { 0 } else { 1 });
            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn in_place_when_padding_fits() {
        let b = sample(true, false, &[], &free(2000));
        let p = tmpfile("pad", &b);
        write(&p, &Edit { title: Some("short".into()), ..Default::default() }).unwrap();
        let a = std::fs::read(&p).unwrap();
        assert_eq!(a.len(), b.len());
        assert_eq!(a[a.len() - 4008..], b[b.len() - 4008..]); // mdat didn't move
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn garbage_does_not_panic() {
        let mut x = 0x9E37_79B9u32;
        for len in [0usize, 3, 8, 17, 100, 5000] {
            let d: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            let _ = edit_items(&d, &all());
            let mut m = boxed(b"moov", &d);
            let _ = edit_moov(&m, &all());
            let _ = shift_offsets(&mut m, 0, 5);
        }
    }

    /// Dev harness: MP4W_JOBS names a file of lines "path<TAB>field=value…" (track=3/12, cover=image path or empty).
    #[test]
    #[ignore]
    fn jobs() {
        let Ok(list) = std::env::var("MP4W_JOBS") else { return };
        for line in std::fs::read_to_string(list).unwrap().lines().filter(|l| !l.trim().is_empty()) {
            let mut parts = line.split('\t');
            let path = parts.next().unwrap();
            let mut e = Edit::default();
            let pair = |v: &str| { let mut s = v.split('/'); (s.next().unwrap_or("0").parse().unwrap_or(0), s.next().unwrap_or("0").parse().unwrap_or(0)) };
            for kv in parts {
                let (k, v) = kv.split_once('=').unwrap();
                let s = Some(v.to_string());
                match k {
                    "title" => e.title = s, "artist" => e.artist = s, "album" => e.album = s, "albumartist" => e.album_artist = s, "year" => e.year = s,
                    "genre" => e.genre = s, "composer" => e.composer = s, "comment" => e.comment = s,
                    "track" => e.track = Some(pair(v)), "disc" => e.disc = Some(pair(v)),
                    "cover" => e.cover = Some(if v.is_empty() { None } else { Some(std::fs::read(v).unwrap()) }),
                    _ => panic!("unknown field {k}"),
                }
            }
            let r = write(Path::new(path), &e);
            println!("{path}: {r:?}");
            // what Grovr's own reader makes of it
            if let Some(i) = crate::dec::probe(Path::new(path)) {
                println!("  probe: {:?} | {:?} | {:?} | {:?} | {}/{} | art {} | {:.3}s", i.title, i.artist, i.album, i.album_artist, i.track, i.disc, i.art.map_or(0, |a| a.len()), i.secs);
            }
        }
    }
}
