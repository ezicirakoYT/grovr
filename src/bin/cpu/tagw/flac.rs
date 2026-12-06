//! FLAC tags (the Vorbis comment block and PICTURE blocks), and the comment packet of Ogg Vorbis / Opus / Speex /
//! Ogg FLAC (the cover there is a METADATA_BLOCK_PICTURE comment: a FLAC picture block in base64).
//! The edit's fields go first in the comment list (readers that take a key's first value then see them); every
//! other comment keeps its bytes and order, and the vendor string is never changed.
use super::Edit;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Padding a rewritten FLAC gets, so later edits can be made in place.
const PAD: usize = 4096;

// ---- Vorbis comments ----

/// A comment list: the vendor string, each "KEY=value" as raw bytes (kept exactly, even when not UTF-8), and whatever
/// follows the list in the packet (Opus allows binary data there).
struct Vc { vendor: Vec<u8>, items: Vec<Vec<u8>>, rest: Vec<u8> }

fn u32le(b: &[u8], at: usize) -> Option<u32> { b.get(at..at + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap())) }
fn u32be(b: &[u8], at: usize) -> Option<u32> { b.get(at..at + 4).map(|x| u32::from_be_bytes(x.try_into().unwrap())) }

fn parse_vc(b: &[u8]) -> Option<Vc> {
    let n = u32le(b, 0)? as usize;
    let vendor = b.get(4..4 + n)?.to_vec();
    let mut p = 4 + n;
    let count = u32le(b, p)? as usize;
    p += 4;
    let mut items = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let n = u32le(b, p)? as usize;
        items.push(b.get(p + 4..p + 4 + n)?.to_vec());
        p += 4 + n;
    }
    Some(Vc { vendor, items, rest: b[p..].to_vec() })
}

fn vc_bytes(v: &Vc) -> Vec<u8> {
    let mut o = Vec::new();
    o.extend((v.vendor.len() as u32).to_le_bytes());
    o.extend(&v.vendor);
    o.extend((v.items.len() as u32).to_le_bytes());
    for c in &v.items { o.extend((c.len() as u32).to_le_bytes()); o.extend(c); }
    o.extend(&v.rest);
    o
}

/// A comment's key, lowercased ("ALBUM ARTIST=x" → "album artist").
fn key(c: &[u8]) -> Vec<u8> { c.split(|&b| b == b'=').next().unwrap_or(&[]).to_ascii_lowercase() }

/// Applies the edit's text fields (and, for Ogg, the cover) to a comment list. `ogg_cover`: the cover lives in the
/// comments (Ogg) rather than in PICTURE blocks (FLAC).
fn edit_vc(v: &mut Vc, e: &Edit, ogg_cover: bool) -> Result<(), String> {
    let mut drop: Vec<&str> = Vec::new();
    let mut new: Vec<Vec<u8>> = Vec::new();
    // every key a field is stored under by some tagger: all of them go, so no stale duplicate survives
    let mut text = |val: &Option<String>, name: &str, keys: &[&'static str]| if let Some(s) = val {
        drop.extend(keys);
        if !s.is_empty() { new.push(format!("{name}={s}").into_bytes()); }
    };
    text(&e.title, "TITLE", &["title"]);
    text(&e.artist, "ARTIST", &["artist"]);
    text(&e.album, "ALBUM", &["album"]);
    text(&e.album_artist, "ALBUMARTIST", &["albumartist", "album artist", "album_artist"]);
    text(&e.year, "DATE", &["date", "year"]);
    let num = |n: u32| if n == 0 { String::new() } else { n.to_string() };
    if let Some((n, t)) = e.track {
        text(&Some(num(n)), "TRACKNUMBER", &["tracknumber", "track"]);
        text(&Some(num(t)), "TRACKTOTAL", &["tracktotal", "totaltracks"]);
    }
    if let Some((n, t)) = e.disc {
        text(&Some(num(n)), "DISCNUMBER", &["discnumber", "disc"]);
        text(&Some(num(t)), "DISCTOTAL", &["disctotal", "totaldiscs"]);
    }
    text(&e.genre, "GENRE", &["genre"]);
    text(&e.composer, "COMPOSER", &["composer"]);
    text(&e.comment, "COMMENT", &["comment", "description"]);
    // the front cover: base64 pictures of type 3, and the old COVERART scheme (always a front cover)
    let cover = e.cover.is_some();
    v.items.retain(|c| {
        let k = key(c);
        if drop.iter().any(|d| d.as_bytes() == k) { return false; }
        if !cover { return true; }
        if k == b"coverart" || k == b"coverartmime" { return false; }
        !(k == b"metadata_block_picture" && b64_decode(c.get(k.len() + 1..).unwrap_or(&[])).and_then(|p| u32be(&p, 0)) == Some(3))
    });
    new.append(&mut v.items);
    if let (true, Some(Some(img))) = (ogg_cover, &e.cover) {
        let mut c = b"METADATA_BLOCK_PICTURE=".to_vec();
        c.extend(b64_encode(&picture(img)?));
        new.push(c);
    }
    v.items = new;
    Ok(())
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(d: &[u8]) -> Vec<u8> {
    let mut o = Vec::with_capacity(d.len().div_ceil(3) * 4);
    for c in d.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 { o.push(if i <= c.len() { B64[(n >> (18 - 6 * i) & 63) as usize] } else { b'=' }); }
    }
    o
}

fn b64_decode(s: &[u8]) -> Option<Vec<u8>> {
    let mut o = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in s {
        let v = match c {
            b'A'..=b'Z' => c - b'A', b'a'..=b'z' => c - b'a' + 26, b'0'..=b'9' => c - b'0' + 52, b'+' => 62, b'/' => 63,
            b'=' => break,
            b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 { bits -= 8; o.push((acc >> bits) as u8); }
    }
    Some(o)
}

// ---- pictures ----

/// A FLAC PICTURE block's body for a front cover (type 3), with MIME type, size and depth read from the image.
fn picture(img: &[u8]) -> Result<Vec<u8>, String> {
    let (mime, w, h, depth, colors) = if img.starts_with(&[0xff, 0xd8]) {
        let (w, h, d) = jpeg_size(img).unwrap_or((0, 0, 0));
        ("image/jpeg", w, h, d, 0)
    } else if img.starts_with(b"\x89PNG\r\n\x1a\n") && img.len() >= 26 {
        let (w, h) = (u32be(img, 16).unwrap(), u32be(img, 20).unwrap());
        let (bits, ct) = (img[24] as u32, img[25]);
        // like libFLAC: a paletted PNG is 24-bit colour (the palette is RGB), with the palette's size as its colours
        let palette = || { let mut p = 8; while let Some(n) = u32be(img, p) { if img.get(p + 4..p + 8) == Some(b"PLTE") { return n / 3; } p += 12 + n as usize; } 0 };
        match ct { 3 => ("image/png", w, h, 24, palette()), _ => ("image/png", w, h, bits * [1, 0, 3, 0, 2, 0, 4][ct.min(6) as usize], 0) }
    } else {
        return Err("the cover must be a JPEG or PNG picture".into());
    };
    let mut o = Vec::with_capacity(img.len() + 64);
    for x in [3, mime.len() as u32] { o.extend(x.to_be_bytes()); }
    o.extend(mime.as_bytes());
    for x in [0, w, h, depth, colors, img.len() as u32] { o.extend(x.to_be_bytes()); } // 0: no description
    o.extend(img);
    Ok(o)
}

/// Width, height and bits per pixel from a JPEG's frame header.
fn jpeg_size(b: &[u8]) -> Option<(u32, u32, u32)> {
    let mut i = 2;
    loop {
        while *b.get(i)? == 0xff && *b.get(i + 1)? == 0xff { i += 1; }
        if b[i] != 0xff { return None; }
        let m = *b.get(i + 1)?;
        if m == 0x01 || (0xd0..=0xd8).contains(&m) { i += 2; continue; }
        let len = u16::from_be_bytes([*b.get(i + 2)?, *b.get(i + 3)?]) as usize;
        if (0xc0..=0xcf).contains(&m) && ![0xc4, 0xc8, 0xcc].contains(&m) {
            let f = b.get(i + 4..i + 10)?;
            return Some((u16::from_be_bytes([f[3], f[4]]) as u32, u16::from_be_bytes([f[1], f[2]]) as u32, f[0] as u32 * f[5] as u32));
        }
        i += 2 + len;
    }
}

// ---- FLAC ----

struct Block { kind: u8, data: Vec<u8> }

/// The metadata of a FLAC stream: where "fLaC" is (after an ID3v2 tag, if one leads), the raw metadata bytes after
/// it, and their blocks. The audio frames start right after the raw bytes.
fn read_flac(f: &mut File) -> Result<(u64, Vec<u8>, Vec<Block>), String> {
    let bad = || "not a FLAC file (or a damaged one)".to_string();
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut h = [0u8; 10];
    f.read_exact(&mut h).map_err(|_| bad())?;
    let start = if &h[0..3] == b"ID3" {
        let n = (h[6] as u64 & 127) << 21 | (h[7] as u64 & 127) << 14 | (h[8] as u64 & 127) << 7 | (h[9] as u64 & 127);
        10 + n + if h[5] & 0x10 != 0 { 10 } else { 0 }
    } else { 0 };
    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).map_err(|_| bad())?;
    if &magic != b"fLaC" { return Err(bad()); }
    let (mut raw, mut blocks) = (Vec::new(), Vec::new());
    loop {
        let mut bh = [0u8; 4];
        f.read_exact(&mut bh).map_err(|_| bad())?;
        let n = u32::from_be_bytes([0, bh[1], bh[2], bh[3]]) as usize;
        if start + 4 + raw.len() as u64 + 4 + n as u64 > len { return Err(bad()); }
        let mut data = vec![0u8; n];
        f.read_exact(&mut data).map_err(|_| bad())?;
        raw.extend(bh);
        raw.extend(&data);
        blocks.push(Block { kind: bh[0] & 0x7f, data });
        if bh[0] & 0x80 != 0 { break; }
    }
    if blocks[0].kind != 0 { return Err(bad()); }
    Ok((start, raw, blocks))
}

/// The edited block list (without padding): every Vorbis comment block edited (one made when there was none and
/// the edit has text to write), and type-3 pictures replaced where the first one stood.
fn edit_blocks(blocks: Vec<Block>, e: &Edit) -> Result<Vec<Block>, String> {
    let mut out = Vec::new();
    let (mut had_vc, mut pic_at) = (false, None);
    for mut b in blocks {
        match b.kind {
            1 => continue,
            4 => {
                let mut v = parse_vc(&b.data).ok_or("its Vorbis comment block is damaged")?;
                edit_vc(&mut v, e, false)?;
                b.data = vc_bytes(&v);
                had_vc = true;
            }
            6 if e.cover.is_some() && u32be(&b.data, 0) == Some(3) => { pic_at.get_or_insert(out.len()); continue; }
            _ => {}
        }
        out.push(b);
    }
    if let Some(Some(img)) = &e.cover { out.insert(pic_at.unwrap_or(out.len()), Block { kind: 6, data: picture(img)? }); }
    if !had_vc {
        let mut v = Vc { vendor: b"Grovr".to_vec(), items: Vec::new(), rest: Vec::new() };
        edit_vc(&mut v, e, false)?;
        if !v.items.is_empty() { out.insert(1, Block { kind: 4, data: vc_bytes(&v) }); }
    }
    if out.iter().any(|b| b.data.len() >= 1 << 24) { return Err("too big for a FLAC tag (16 MB per picture or comment block)".into()); }
    Ok(out)
}

/// The metadata bytes for `blocks`, then a padding block of `pad` bytes when given; the last block is marked last.
fn blocks_bytes(blocks: &[Block], pad: Option<usize>) -> Vec<u8> {
    let mut o = Vec::new();
    let pad_block = pad.map(|n| Block { kind: 1, data: vec![0; n] });
    let all: Vec<&Block> = blocks.iter().chain(pad_block.as_ref()).collect();
    for (i, b) in all.iter().enumerate() {
        o.push(b.kind | if i + 1 == all.len() { 0x80 } else { 0 });
        o.extend(&(b.data.len() as u32).to_be_bytes()[1..]);
        o.extend(&b.data);
    }
    o
}

pub fn write_flac(path: &Path, e: &Edit) -> Result<(), String> {
    let mut f = File::open(path).map_err(|e| format!("couldn't open the file: {e}"))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let (start, raw, blocks) = read_flac(&mut f)?;
    let old_pad: usize = blocks.iter().filter(|b| b.kind == 1).map(|b| b.data.len()).sum();
    let audio = start + 4 + raw.len() as u64;
    let nb = edit_blocks(blocks, e)?;
    let n = blocks_bytes(&nb, None).len();
    // in place when it fits the old space (its padding absorbing the difference), unless that would leave a lot more
    // padding than there was (a big cover removed): then a rewrite gives the space back
    let fit = if n == raw.len() { Some(None) } else if n + 4 <= raw.len() && raw.len() - n - 4 <= old_pad.max(1 << 20) { Some(Some(raw.len() - n - 4)) } else { None };
    if let Some(pad) = fit {
        let meta = blocks_bytes(&nb, pad);
        if meta == raw { return Ok(()); }
        drop(f);
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let mut w = std::fs::OpenOptions::new().write(true).open(path).map_err(|e| format!("couldn't write the file: {e}"))?;
        w.seek(SeekFrom::Start(start + 4)).and_then(|_| w.write_all(&meta)).and_then(|_| w.sync_all()).map_err(|e| format!("couldn't write the file: {e}"))?;
        if let Some(t) = mtime { let _ = w.set_modified(t); }
        return Ok(());
    }
    let meta = blocks_bytes(&nb, Some(PAD));
    let tmp = tmp_path(path);
    let res = (|| -> std::io::Result<()> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        f.seek(SeekFrom::Start(0))?;
        std::io::copy(&mut (&mut f).take(start + 4), &mut w)?; // an ID3v2 tag before the stream stays, and "fLaC"
        w.write_all(&meta)?;
        f.seek(SeekFrom::Start(audio))?;
        std::io::copy(&mut BufReader::with_capacity(1 << 20, &mut f), &mut w)?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()
    })();
    drop(f);
    // check: the new file reads back as FLAC with exactly the old audio bytes after its metadata
    let ok = res.map_err(|e| e.to_string()).and_then(|_| {
        let mut t = File::open(&tmp).map_err(|e| e.to_string())?;
        let (s2, raw2, _) = read_flac(&mut t)?;
        let len2 = t.metadata().map_err(|e| e.to_string())?.len();
        if raw2 == meta && s2 == start && len2 + audio == s2 + 4 + raw2.len() as u64 + len { Ok(()) } else { Err("the new file didn't check out".into()) }
    });
    if let Err(err) = ok { let _ = std::fs::remove_file(&tmp); return Err(format!("couldn't write the tags: {err}")); }
    super::swap_in(path, &tmp)
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".grovr-tmp");
    PathBuf::from(s)
}

// ---- Ogg ----

const CRC: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 { c = if c & 0x8000_0000 != 0 { c << 1 ^ 0x04c1_1db7 } else { c << 1 }; k += 1; }
        t[i] = c;
        i += 1;
    }
    t
};

/// Sets an Ogg page's checksum (computed with the checksum field zeroed).
fn set_crc(p: &mut [u8]) {
    p[22..26].fill(0);
    let c = p.iter().fold(0u32, |c, &b| c << 8 ^ CRC[((c >> 24) as u8 ^ b) as usize]);
    p[22..26].copy_from_slice(&c.to_le_bytes());
}

/// Reads into all of `buf`, or less at the end of the file; how much it read.
fn fill(r: &mut impl Read, buf: &mut [u8]) -> Result<usize, String> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(n)
}

/// The next page (header, lacing and body): empty at the end of the file; not `whole` when the file ends inside it
/// or something other than a page is there.
fn read_page(r: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut p = vec![0u8; 27];
    let n = fill(r, &mut p)?;
    p.truncate(n);
    if n < 27 || &p[0..4] != b"OggS" { return Ok(p); }
    p.resize(27 + p[26] as usize, 0);
    let n = fill(r, &mut p[27..])?;
    p.truncate(27 + n);
    let body: usize = p[27..].iter().map(|&x| x as usize).sum();
    let at = p.len();
    p.resize(at + body, 0);
    let n = fill(r, &mut p[at..])?;
    p.truncate(at + n);
    Ok(p)
}

fn whole(p: &[u8]) -> bool {
    p.len() >= 27 && &p[0..4] == b"OggS" && p.len() >= 27 + p[26] as usize && p.len() == 27 + p[26] as usize + p[27..27 + p[26] as usize].iter().map(|&x| x as usize).sum::<usize>()
}

fn serial(p: &[u8]) -> u32 { u32le(p, 14).unwrap() }

#[derive(Clone, Copy, PartialEq)]
enum Codec { Vorbis, Opus, Speex, Flac }

/// The header packets of the first stream, and the pages they fill (the last header packet must end its page).
struct Heads { codec: Codec, packets: Vec<Vec<u8>>, pages: Vec<Vec<u8>> }

fn read_heads(r: &mut impl Read) -> Result<Heads, String> {
    let (mut packets, mut pages, mut cur) = (Vec::<Vec<u8>>::new(), Vec::<Vec<u8>>::new(), Vec::new());
    let mut codec = None;
    loop {
        let p = read_page(r)?;
        if !whole(&p) { return Err(if p.is_empty() { "the Ogg file ends inside its headers" } else { "not an Ogg file (or a damaged one)" }.into()); }
        if pages.is_empty() && p[5] & 2 == 0 { return Err("not an Ogg file (no stream starts it)".into()); }
        if pages.first().is_some_and(|f| serial(f) != serial(&p)) { return Err("an Ogg file with several streams in its headers: not supported".into()); }
        let lace = p[27..27 + p[26] as usize].to_vec();
        let mut at = 27 + lace.len();
        for (i, &l) in lace.iter().enumerate() {
            cur.extend(&p[at..at + l as usize]);
            at += l as usize;
            if l == 255 { continue; }
            packets.push(std::mem::take(&mut cur));
            let first = &packets[0];
            if packets.len() == 1 {
                codec = Some(if first.starts_with(b"\x01vorbis") { Codec::Vorbis } else if first.starts_with(b"OpusHead") { Codec::Opus }
                    else if first.starts_with(b"Speex   ") { Codec::Speex } else if first.starts_with(b"\x7fFLAC") && first.len() >= 51 { Codec::Flac }
                    else { return Err("an Ogg stream that isn't Vorbis, Opus, Speex or FLAC".into()) });
            }
            let done = match codec.unwrap() {
                Codec::Vorbis => packets.len() == 3,
                Codec::Opus => packets.len() == 2,
                Codec::Speex => packets.len() == 2 + u32le(first, 68).unwrap_or(0).min(16) as usize,
                // the mapping packet says how many header packets follow (0: unknown, the last block is flagged)
                Codec::Flac => match u16::from_be_bytes([first[7], first[8]]) { 0 => packets.len() > 1 && packets.last().unwrap().first().is_some_and(|b| b & 0x80 != 0), n => packets.len() == 1 + n as usize },
            };
            if done {
                if i + 1 != lace.len() { return Err("audio starts on a header page of the Ogg file: not supported".into()); }
                pages.push(p);
                return Ok(Heads { codec: codec.unwrap(), packets, pages });
            }
        }
        pages.push(p);
    }
}

/// The header packets with the edit applied.
fn edit_heads(h: &Heads, e: &Edit) -> Result<Vec<Vec<u8>>, String> {
    let mut pk = h.packets.clone();
    let damaged = || "the Ogg file's comment header is damaged".to_string();
    let (magic, framing): (&[u8], bool) = match h.codec {
        Codec::Vorbis => (b"\x03vorbis", true),
        Codec::Opus => (b"OpusTags", false),
        Codec::Speex => (b"", false),
        Codec::Flac => {
            // FLAC metadata blocks, one per packet after the mapping packet (which carries STREAMINFO)
            let mut blocks = vec![Block { kind: 0, data: pk[0].get(17..).ok_or_else(damaged)?.to_vec() }];
            for p in &pk[1..] { blocks.push(Block { kind: p.first().ok_or_else(damaged)? & 0x7f, data: p.get(4..).ok_or_else(damaged)?.to_vec() }); }
            let nb = edit_blocks(blocks, e)?;
            let mut out = vec![pk[0].clone()];
            for (i, b) in nb.iter().enumerate().skip(1) {
                let mut p = vec![b.kind | if i + 1 == nb.len() { 0x80 } else { 0 }];
                p.extend(&(b.data.len() as u32).to_be_bytes()[1..]);
                p.extend(&b.data);
                out.push(p);
            }
            if u16::from_be_bytes([pk[0][7], pk[0][8]]) != 0 { out[0][7..9].copy_from_slice(&(nb.len() as u16 - 1).to_be_bytes()); }
            return Ok(out);
        }
    };
    if !pk[1].starts_with(magic) { return Err(damaged()); }
    let mut v = parse_vc(&pk[1][magic.len()..]).ok_or_else(damaged)?;
    if framing { v.rest = vec![1]; } // Vorbis: the framing bit (anything after it is meaningless)
    edit_vc(&mut v, e, true)?;
    pk[1] = [magic, &vc_bytes(&v)].concat();
    Ok(pk)
}

/// Pages for header packets: the first alone on its page (marked as the stream's start), the rest packed after it,
/// the last ending its page. Granule 0 where a packet ends, -1 on pages where none does.
fn paginate(packets: &[Vec<u8>], serial: u32, eos: bool) -> Vec<Vec<u8>> {
    let mut pages = Vec::new();
    for (g, group) in [&packets[..1], &packets[1..]].into_iter().enumerate() {
        // (lacing value, bytes) per segment, and whether a packet ends with it
        let mut segs: Vec<(&[u8], bool)> = Vec::new();
        for p in group {
            let mut c = p.chunks(255).collect::<Vec<_>>();
            if p.len() % 255 == 0 { c.push(&[]); }
            let n = c.len();
            segs.extend(c.into_iter().enumerate().map(|(i, s)| (s, i + 1 == n)));
        }
        let mut cont = false;
        let n = segs.len().div_ceil(255);
        for (ci, chunk) in segs.chunks(255).enumerate() {
            let last = ci + 1 == n;
            let mut p = b"OggS\0".to_vec();
            p.push(cont as u8 | if g == 0 { 2 } else { 0 } | if eos && g == 1 && last { 4 } else { 0 });
            p.extend(if chunk.iter().any(|s| s.1) { 0u64 } else { u64::MAX }.to_le_bytes());
            p.extend(serial.to_le_bytes());
            p.extend((pages.len() as u32).to_le_bytes());
            p.extend([0; 4]);
            p.push(chunk.len() as u8);
            p.extend(chunk.iter().map(|s| s.0.len() as u8));
            for s in chunk { p.extend(s.0); }
            set_crc(&mut p);
            pages.push(p);
            cont = !chunk.last().unwrap().1;
        }
    }
    pages
}

pub fn write_ogg(path: &Path, e: &Edit) -> Result<(), String> {
    let f = File::open(path).map_err(|e| format!("couldn't open the file: {e}"))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut r = BufReader::with_capacity(1 << 20, f);
    let h = read_heads(&mut r)?;
    let pk = edit_heads(&h, e)?;
    if pk == h.packets { return Ok(()); }
    let ser = serial(&h.pages[0]);
    let pages = paginate(&pk, ser, h.pages.last().unwrap()[5] & 4 != 0);
    let old_head: u64 = h.pages.iter().map(|p| p.len() as u64).sum();
    let new_head: u64 = pages.iter().map(|p| p.len() as u64).sum();
    // later pages of the stream move by the change in header page count (until a new chained stream starts)
    let delta = pages.len() as i64 - h.pages.len() as i64;
    let tmp = tmp_path(path);
    let res = (|| -> Result<(), String> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp).map_err(|e| e.to_string())?);
        for p in &pages { w.write_all(p).map_err(|e| e.to_string())?; }
        if delta == 0 {
            std::io::copy(&mut r, &mut w).map_err(|e| e.to_string())?;
        } else {
            let mut ours = true;
            loop {
                let mut p = read_page(&mut r)?;
                // a file cut short, or junk after the pages: kept as it is
                if !whole(&p) { w.write_all(&p).map_err(|e| e.to_string())?; std::io::copy(&mut r, &mut w).map_err(|e| e.to_string())?; break; }
                ours &= p[5] & 2 == 0;
                if ours && serial(&p) == ser {
                    let seq = (u32le(&p, 18).unwrap() as i64 + delta) as u32;
                    p[18..22].copy_from_slice(&seq.to_le_bytes());
                    set_crc(&mut p);
                }
                w.write_all(&p).map_err(|e| e.to_string())?;
            }
        }
        w.into_inner().map_err(|e| e.into_error().to_string())?.sync_all().map_err(|e| e.to_string())?;
        // check: the new headers read back as written, and everything after them is all there
        let mut t = BufReader::new(File::open(&tmp).map_err(|e| e.to_string())?);
        let back = read_heads(&mut t)?;
        let len2 = std::fs::metadata(&tmp).map_err(|e| e.to_string())?.len();
        if back.packets != pk || len2 + old_head != len + new_head { return Err("the new file didn't check out".into()); }
        Ok(())
    })();
    drop(r);
    if let Err(err) = res { let _ = std::fs::remove_file(&tmp); return Err(format!("couldn't write the tags: {err}")); }
    super::swap_in(path, &tmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip() {
        for n in 0..40 {
            let d: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(b64_decode(&b64_encode(&d)).unwrap(), d);
        }
        assert_eq!(b64_encode(b"foob"), b"Zm9vYg==");
    }

    #[test]
    fn variants_replaced_others_kept() {
        let items = ["album artist=Old", "ALBUMARTIST=Old2", "Album_Artist=Old3", "REPLAYGAIN_TRACK_GAIN=-6.5 dB", "TOTALTRACKS=9", "TRACK=3", "description=x", "TITLE=keep"];
        let mut v = Vc { vendor: b"v".to_vec(), items: items.iter().map(|s| s.as_bytes().to_vec()).collect(), rest: vec![] };
        let e = Edit { album_artist: Some("新しい".into()), track: Some((4, 0)), comment: Some(String::new()), ..Default::default() };
        edit_vc(&mut v, &e, false).unwrap();
        let got: Vec<String> = v.items.iter().map(|c| String::from_utf8(c.clone()).unwrap()).collect();
        assert_eq!(got, ["ALBUMARTIST=新しい", "TRACKNUMBER=4", "REPLAYGAIN_TRACK_GAIN=-6.5 dB", "TITLE=keep"]);
        assert!(parse_vc(&vc_bytes(&v)).is_some());
    }

    #[test]
    fn ogg_pages_round_trip() {
        let pk = vec![b"OpusHead....".to_vec(), vec![7u8; 70000], vec![1u8; 510]];
        let pages = paginate(&pk, 42, false);
        let mut all = Vec::new();
        for p in &pages { all.extend(p); }
        let mut c = std::io::Cursor::new(all);
        // read_heads wants Opus' two packets: the third is left over, so check the packets by hand
        let mut got = Vec::new();
        let mut cur = Vec::<u8>::new();
        loop {
            let mut p = read_page(&mut c).unwrap();
            if p.is_empty() { break; }
            let crc = p[22..26].to_vec();
            set_crc(&mut p);
            assert_eq!(crc, &p[22..26]);
            let ns = p[26] as usize;
            let mut at = 27 + ns;
            for &l in &p[27..27 + ns] { cur.extend(&p[at..at + l as usize]); at += l as usize; if l < 255 { got.push(std::mem::take(&mut cur)); } }
        }
        assert_eq!(got, pk);
    }

    /// Edits real files, driven from outside: GROVR_TAGW_JOB names a file of lines
    /// "path<TAB>field=value<TAB>…" (fields: title artist album album_artist year track disc genre composer comment
    /// cover; track/disc as "n/total"; cover=<image path>, or empty to remove; "\n" in a value is a newline).
    #[test]
    fn job() {
        let Ok(job) = std::env::var("GROVR_TAGW_JOB") else { return };
        for line in std::fs::read_to_string(job).unwrap().lines().filter(|l| !l.trim().is_empty()) {
            let mut parts = line.split('\t');
            let path = PathBuf::from(parts.next().unwrap());
            let mut e = Edit::default();
            for kv in parts {
                let (k, v) = kv.split_once('=').unwrap();
                let v = v.replace("\\n", "\n");
                let pair = |v: &str| { let (a, b) = v.split_once('/').unwrap_or((v, "0")); (a.parse().unwrap(), b.parse().unwrap()) };
                match k {
                    "title" => e.title = Some(v), "artist" => e.artist = Some(v), "album" => e.album = Some(v),
                    "album_artist" => e.album_artist = Some(v), "year" => e.year = Some(v), "genre" => e.genre = Some(v),
                    "composer" => e.composer = Some(v), "comment" => e.comment = Some(v),
                    "track" => e.track = Some(pair(&v)), "disc" => e.disc = Some(pair(&v)),
                    "cover" => e.cover = Some(if v.is_empty() { None } else { Some(std::fs::read(&v).unwrap()) }),
                    _ => panic!("unknown field {k}"),
                }
            }
            let r = super::super::write(&path, &e);
            println!("JOB {} => {:?}", path.display(), r);
        }
    }
}
