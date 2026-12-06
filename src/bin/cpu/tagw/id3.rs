//! ID3v2 tags: MP3 / MP2 / MP1 / ADTS AAC (tag at the start, an ID3v1 tag at the end), WAV (an "id3 " chunk, plus
//! the LIST/INFO items), AIFF (an "ID3 " chunk) and DSF (the tag at the end, where the header points).
//! A file keeps its tag's version (2.3 or 2.4; a 2.2 tag becomes 2.3); a new tag is 2.3, which Windows Explorer and
//! MusicBee read best. Frames the edit doesn't name are kept byte for byte; the tag is written without unsynchronisation
//! and without an extended header (its CRC would no longer match).
use super::{swap_in, Edit};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

type R<T> = std::io::Result<T>;
fn bad<T>(m: &str) -> R<T> { Err(std::io::Error::new(std::io::ErrorKind::InvalidData, m)) }

/// Room left after the frames when a tag has to grow, so later edits fit in place.
const PAD: usize = 2048;

struct Frame { id: [u8; 4], flags: [u8; 2], data: Vec<u8> }
/// `rest`: what followed the last frame Grovr could read (junk in the padding, or frames behind a broken one), kept as
/// it was.
struct Tag { ver: u8, frames: Vec<Frame>, rest: Vec<u8> }

fn syncsafe(b: &[u8]) -> usize { b.iter().fold(0, |n, &c| n << 7 | (c & 127) as usize) }
fn syncsafe_bytes(n: usize) -> [u8; 4] { [(n >> 21 & 127) as u8, (n >> 14 & 127) as u8, (n >> 7 & 127) as u8, (n & 127) as u8] }
/// Undoes unsynchronisation (FF 00 → FF).
fn unsync(b: &[u8]) -> Vec<u8> { b.iter().enumerate().filter(|&(i, &c)| !(c == 0 && i > 0 && b[i - 1] == 0xff)).map(|(_, &c)| c).collect() }

/// The whole tag's length from its 10-byte header (header, extended header, frames, padding, footer).
fn tag_len(h: &[u8]) -> Option<u64> {
    if h.len() < 10 || &h[0..3] != b"ID3" || !(2..=4).contains(&h[3]) || h[6..10].iter().any(|&c| c & 0x80 != 0) { return None; }
    Some(10 + syncsafe(&h[6..10]) as u64 + if h[3] == 4 && h[5] & 0x10 != 0 { 10 } else { 0 })
}

/// A whole tag (from "ID3") into frames, with unsynchronisation undone.
fn parse(b: &[u8]) -> Tag {
    let (ver, flags) = (b[3], b[5]);
    let end = (10 + syncsafe(&b[6..10])).min(b.len());
    // 2.2 / 2.3 unsynchronise the whole tag, 2.4 each frame
    let mut body = if flags & 0x80 != 0 && ver < 4 { unsync(&b[10..end]) } else { b[10..end].to_vec() };
    if flags & 0x40 != 0 && ver >= 3 && body.len() >= 4 {
        let n = if ver == 4 { syncsafe(&body[0..4]) } else { 4 + u32::from_be_bytes(body[0..4].try_into().unwrap()) as usize };
        body.drain(..n.min(body.len()));
    }
    if ver == 2 { return Tag { ver: 3, frames: from_v22(&body), rest: Vec::new() }; }
    let clean = |at: usize| body[at..].iter().all(|&c| c == 0);
    let (mut fr, mut at) = frames(&body, ver == 4);
    // some writers (old iTunes) put plain sizes into 2.4 frames: take them when only they make sense of the tag
    if ver == 4 && !clean(at) { let (f2, a2) = frames(&body, false); if clean(a2) { (fr, at) = (f2, a2); } }
    if ver == 4 { for f in &mut fr { if flags & 0x80 != 0 || f.flags[1] & 2 != 0 { f.data = unsync(&f.data); f.flags[1] &= !2; } } }
    let mut rest = body[at..].to_vec();
    while rest.last() == Some(&0) { rest.pop(); }
    Tag { ver, frames: fr, rest }
}

/// The frames of a 2.3 / 2.4 tag body, and where they stop: at the padding, or at the first thing that isn't a frame.
fn frames(b: &[u8], ss: bool) -> (Vec<Frame>, usize) {
    let (mut out, mut i) = (Vec::new(), 0);
    let idc = |c: u8| c.is_ascii_uppercase() || c.is_ascii_digit();
    while i + 10 <= b.len() {
        let (id, s) = (&b[i..i + 4], &b[i + 4..i + 8]);
        // iTunes / GarageBand put 2.2's three-letter IDs into 2.3 tags padded with a space ("PRV ")
        if !idc(id[0]) || !id[1..].iter().all(|&c| idc(c) || c == b' ') || (ss && s.iter().any(|&c| c & 0x80 != 0)) { break; }
        let n = if ss { syncsafe(s) } else { u32::from_be_bytes(s.try_into().unwrap()) as usize };
        if i + 10 + n > b.len() { break; }
        out.push(Frame { id: id.try_into().unwrap(), flags: [b[i + 8], b[i + 9]], data: b[i + 10..i + 10 + n].to_vec() });
        i += 10 + n;
    }
    (out, i)
}

/// 2.2's three-letter frames and their 2.3 names; the rest (encrypted meta, unknown) can't move over.
const V22: &str = "TT1TIT1TT2TIT2TT3TIT3TP1TPE1TP2TPE2TP3TPE3TP4TPE4TCMTCOMTXTTEXTTLATLANTCOTCONTALTALBTPATPOSTRKTRCKTRCTSRC\
TYETYERTDATDATTIMTIMETRDTRDATMTTMEDTFTTFLTTBPTBPMTCRTCOPTPBTPUBTENTENCTSSTSSETOFTOFNTLETLENTSITSIZTDYTDLYTKETKEY\
TOTTOALTOATOPETOLTOLYTORTORYTXXTXXXWAFWOAFWARWOARWASWOASWCMWCOMWCPWCOPWPBWPUBWXXWXXXIPLIPLSMCIMCDIETCETCOMLLMLLT\
STCSYTCULTUSLTSLTSYLTCOMCOMMRVARVADEQUEQUAREVRVRBGEOGEOBCNTPCNTPOPPOPMBUFRBUFCRAAENCLNKLINKTCPTCMPTS2TSO2TSATSOA\
TSCTSOCTSPTSOPTSTTSOT";
fn from_v22(b: &[u8]) -> Vec<Frame> {
    let (mut out, mut i) = (Vec::new(), 0);
    while i + 6 <= b.len() && b[i] != 0 {
        let n = (b[i + 3] as usize) << 16 | (b[i + 4] as usize) << 8 | b[i + 5] as usize;
        let (id, Some(d)) = (&b[i..i + 3], b.get(i + 6..i + 6 + n)) else { break };
        if id == b"PIC" && d.len() >= 5 {
            // PIC names the picture format in three letters where APIC has a MIME type
            let mime: &[u8] = if d[1..4].eq_ignore_ascii_case(b"PNG") { b"image/png\0" } else { b"image/jpeg\0" };
            out.push(Frame { id: *b"APIC", flags: [0, 0], data: [&d[..1], mime, &d[4..]].concat() });
        } else if let Some(k) = V22.as_bytes().chunks(7).find(|k| &k[..3] == id) {
            out.push(Frame { id: k[3..7].try_into().unwrap(), flags: [0, 0], data: d.to_vec() });
        }
        i += 6 + n;
    }
    out
}

fn frame_bytes(t: &Tag) -> Vec<u8> {
    let mut o = Vec::new();
    // frames with 2.2-style IDs ("PRV ") go last: symphonia (so Grovr) takes one for padding and stops reading there
    let odd = |f: &&Frame| f.id.contains(&b' ');
    for f in t.frames.iter().filter(|f| !odd(f)).chain(t.frames.iter().filter(odd)) {
        o.extend_from_slice(&f.id);
        o.extend_from_slice(&if t.ver == 4 { syncsafe_bytes(f.data.len()) } else { (f.data.len() as u32).to_be_bytes() });
        o.extend_from_slice(&f.flags);
        o.extend_from_slice(&f.data);
    }
    o.extend_from_slice(&t.rest);
    o
}

/// The tag: header, frames, then zero padding up to `total` bytes.
fn tag_bytes(ver: u8, frames: &[u8], total: u64) -> R<Vec<u8>> {
    if total - 10 >= 1 << 28 { return bad("the tag would be too big for ID3 (256 MB)"); }
    let mut o = Vec::with_capacity(total as usize);
    o.extend_from_slice(&[b'I', b'D', b'3', ver, 0, 0]);
    o.extend_from_slice(&syncsafe_bytes(total as usize - 10));
    o.extend_from_slice(frames);
    o.resize(total as usize, 0);
    Ok(o)
}
/// A grown tag's size: the frames plus fresh padding, kept even for the chunked formats.
fn grown(frames: usize) -> u64 { ((10 + frames + PAD + 1) & !1) as u64 }

/// Text as a frame's encoding byte and bytes: UTF-16 with a BOM in 2.3, UTF-8 in 2.4.
fn text(ver: u8, s: &str) -> Vec<u8> {
    if ver == 4 { return [&[3u8][..], s.as_bytes()].concat(); }
    let mut v = vec![1, 0xff, 0xfe];
    for u in s.encode_utf16() { v.extend_from_slice(&u.to_le_bytes()); }
    v
}

/// Replaces the frames `is` picks with `new` (at the first one's place, else before the pictures), or removes them.
fn put(t: &mut Tag, is: impl Fn(&Frame) -> bool, new: Option<Frame>) {
    let at = t.frames.iter().position(&is);
    t.frames.retain(|f| !is(f));
    if let Some(f) = new {
        let at = at.unwrap_or_else(|| t.frames.iter().position(|f| &f.id == b"APIC").unwrap_or(t.frames.len()));
        t.frames.insert(at, f);
    }
}

/// A COMM frame with an empty description (the plain comment; iTunes' "iTunNORM" and the like have names).
fn plain_comment(d: &[u8]) -> bool {
    let Some(r) = d.get(4..) else { return true };
    match d[0] {
        1 | 2 => { let r = if r.starts_with(&[0xff, 0xfe]) || r.starts_with(&[0xfe, 0xff]) { &r[2..] } else { r }; r.len() < 2 || r[..2] == [0, 0] }
        _ => r.first().map_or(true, |&c| c == 0),
    }
}
/// An APIC frame's picture type (after the encoding byte and the MIME type).
fn pic_type(d: &[u8]) -> Option<u8> { let z = d.get(1..)?.iter().position(|&c| c == 0)?; d.get(2 + z).copied() }
fn mime(b: &[u8]) -> &'static str {
    if b.starts_with(b"\x89PNG") { "image/png" } else if b.starts_with(b"GIF8") { "image/gif" } else if b.starts_with(b"BM") { "image/bmp" }
    else if b.len() > 12 && &b[8..12] == b"WEBP" { "image/webp" } else { "image/jpeg" }
}
fn nt((n, t): (u32, u32)) -> String { if t > 0 { format!("{n}/{t}") } else { n.to_string() } }
/// "2024-05-01" → Some("0105"): 2.3 keeps the day and month apart from the year (TDAT, DDMM).
fn ddmm(y: &str) -> Option<String> {
    let b = y.as_bytes();
    (b.len() >= 10 && b[4] == b'-' && b[7] == b'-' && [5, 6, 8, 9].iter().all(|&i| b[i].is_ascii_digit())).then(|| format!("{}{}", &y[8..10], &y[5..7]))
}

fn apply(t: &mut Tag, e: &Edit) {
    let v = t.ver;
    let tf = |id: &[u8; 4], s: &str| Frame { id: *id, flags: [0, 0], data: text(v, s) };
    let some = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
    for (id, val) in [(b"TIT2", &e.title), (b"TPE1", &e.artist), (b"TALB", &e.album), (b"TPE2", &e.album_artist), (b"TCON", &e.genre), (b"TCOM", &e.composer)] {
        if let Some(s) = val { put(t, |f| &f.id == id, some(s).map(|s| tf(id, &s))); }
    }
    if let Some(y) = &e.year {
        let y = some(y);
        // every date frame of either version goes, so no stale one contradicts the new date
        let dates = |f: &Frame| matches!(&f.id, b"TDRC" | b"TYER" | b"TDAT" | b"TIME" | b"TRDA");
        if v == 4 { put(t, dates, y.map(|y| tf(b"TDRC", &y))); } else {
            let d = y.as_deref().and_then(ddmm);
            put(t, |f| dates(f) && &f.id != b"TDAT", y.map(|y| tf(b"TYER", &y.chars().take(4).collect::<String>())));
            put(t, |f| &f.id == b"TDAT", d.map(|d| tf(b"TDAT", &d)));
        }
    }
    for (id, val) in [(b"TRCK", e.track), (b"TPOS", e.disc)] {
        if let Some(x) = val { put(t, |f| &f.id == id, (x != (0, 0)).then(|| tf(id, &nt(x)))); }
    }
    if let Some(c) = &e.comment {
        let new = some(c).map(|c| {
            let mut d = vec![if v == 4 { 3 } else { 1 }];
            d.extend_from_slice(b"eng");
            d.extend_from_slice(if v == 4 { &[0u8][..] } else { &[0xff, 0xfe, 0, 0][..] });
            d.extend_from_slice(&text(v, &c)[1..]);
            Frame { id: *b"COMM", flags: [0, 0], data: d }
        });
        put(t, |f| &f.id == b"COMM" && plain_comment(&f.data), new);
    }
    if let Some(c) = &e.cover {
        let new = c.as_ref().map(|img| Frame { id: *b"APIC", flags: [0, 0], data: [&[0u8][..], mime(img).as_bytes(), &[0, 3, 0][..], &img[..]].concat() });
        // the front cover (type 3); a tag without one keeps its cover as "Other" (type 0), as some taggers write it
        let ty = if t.frames.iter().any(|f| &f.id == b"APIC" && pic_type(&f.data) == Some(3)) { 3 } else { 0 };
        put(t, |f| &f.id == b"APIC" && pic_type(&f.data) == Some(ty), new);
    }
}

const GENRES: &str = "Blues|Classic Rock|Country|Dance|Disco|Funk|Grunge|Hip-Hop|Jazz|Metal|New Age|Oldies|Other|Pop|R&B|Rap|Reggae|Rock|\
Techno|Industrial|Alternative|Ska|Death Metal|Pranks|Soundtrack|Euro-Techno|Ambient|Trip-Hop|Vocal|Jazz+Funk|Fusion|Trance|Classical|\
Instrumental|Acid|House|Game|Sound Clip|Gospel|Noise|Alternative Rock|Bass|Soul|Punk|Space|Meditative|Instrumental Pop|Instrumental Rock|\
Ethnic|Gothic|Darkwave|Techno-Industrial|Electronic|Pop-Folk|Eurodance|Dream|Southern Rock|Comedy|Cult|Gangsta|Top 40|Christian Rap|\
Pop/Funk|Jungle|Native American|Cabaret|New Wave|Psychedelic|Rave|Showtunes|Trailer|Lo-Fi|Tribal|Acid Punk|Acid Jazz|Polka|Retro|\
Musical|Rock & Roll|Hard Rock|Folk|Folk-Rock|National Folk|Swing|Fast Fusion|Bebop|Latin|Revival|Celtic|Bluegrass|Avantgarde|\
Gothic Rock|Progressive Rock|Psychedelic Rock|Symphonic Rock|Slow Rock|Big Band|Chorus|Easy Listening|Acoustic|Humour|Speech|Chanson|\
Opera|Chamber Music|Sonata|Symphony|Booty Bass|Primus|Porn Groove|Satire|Slow Jam|Club|Tango|Samba|Folklore|Ballad|Power Ballad|\
Rhythmic Soul|Freestyle|Duet|Punk Rock|Drum Solo|A Cappella|Euro-House|Dance Hall|Goa|Drum & Bass|Club-House|Hardcore|Terror|Indie|\
BritPop|Afro-Punk|Polsk Punk|Beat|Christian Gangsta Rap|Heavy Metal|Black Metal|Crossover|Contemporary Christian|Christian Rock|\
Merengue|Salsa|Thrash Metal|Anime|JPop|Synthpop";

/// The ID3v1 tag in step with the edit. Text that isn't Latin-1 (a Japanese title) leaves its field blank rather than
/// garbled; readers then take the ID3v2 value.
fn v1_update(t: &mut [u8; 128], e: &Edit) {
    let set = |t: &mut [u8; 128], r: std::ops::Range<usize>, s: &str| {
        let f = &mut t[r];
        f.fill(0);
        if s.chars().all(|c| (c as u32) < 256) { for (d, c) in f.iter_mut().zip(s.trim().chars()) { *d = c as u8; } }
    };
    for (r, v) in [(3..33, &e.title), (33..63, &e.artist), (63..93, &e.album)] { if let Some(s) = v { set(t, r, s); } }
    if let Some(y) = &e.year { set(t, 93..97, &y.trim().chars().take(4).collect::<String>()); }
    // ID3v1.1: a zero byte, then the track number, in the comment's last two bytes
    if let Some((n, _)) = e.track {
        if (1..=255).contains(&n) { t[125] = 0; t[126] = n as u8; } else if t[125] == 0 { t[126] = 0; }
    }
    if let Some(c) = &e.comment { let w = if t[125] == 0 && t[126] != 0 { 28 } else { 30 }; set(t, 97..97 + w, c); }
    if let Some(g) = &e.genre { t[127] = GENRES.split('|').position(|x| x.eq_ignore_ascii_case(g.trim())).map_or(255, |i| i as u8); }
}

/// The file's last 128 bytes when they are an ID3v1 tag that starts at or after `min`.
fn read_v1(f: &mut File, len: u64, min: u64) -> R<Option<[u8; 128]>> {
    if len < min + 128 { return Ok(None); }
    let mut t = [0u8; 128];
    f.seek(SeekFrom::Start(len - 128))?;
    f.read_exact(&mut t)?;
    Ok((&t[..3] == b"TAG").then_some(t))
}
fn read_at(f: &mut File, at: u64, n: u64) -> R<Vec<u8>> {
    let mut b = vec![0u8; n as usize];
    f.seek(SeekFrom::Start(at))?;
    f.read_exact(&mut b)?;
    Ok(b)
}
/// The tag at `at` (`n` bytes of room there), if it is one.
fn read_tag(f: &mut File, at: u64, n: u64) -> R<Option<Tag>> {
    if n < 10 { return Ok(None); }
    let Some(l) = tag_len(&read_at(f, at, 10)?) else { return Ok(None) };
    Ok(Some(parse(&read_at(f, at, l.min(n))?)))
}
fn copy(src: &mut File, out: &mut impl Write, from: u64, n: u64) -> R<()> {
    src.seek(SeekFrom::Start(from))?;
    if std::io::copy(&mut src.take(n), out)? != n { return bad("the file ended early"); }
    Ok(())
}

/// Overwrites byte ranges of the file (the new tag fits the old space), keeping its timestamp as swap_in does.
fn in_place(path: &Path, writes: &[(u64, &[u8])]) -> R<()> {
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let mut f = OpenOptions::new().write(true).open(path)?;
    for (at, b) in writes { f.seek(SeekFrom::Start(*at))?; f.write_all(b)?; }
    f.sync_all()?;
    if let Some(t) = mtime { let _ = f.set_modified(t); }
    Ok(())
}

/// Builds the new file beside the original, checks it (its length, the tag read back at `tag_at`), then swaps it in.
/// `build` returns the length it wrote.
fn via_tmp(path: &Path, tag_at: u64, tag: &[u8], build: impl FnOnce(&mut File, &mut BufWriter<File>) -> R<u64>) -> R<()> {
    let mut s = path.as_os_str().to_owned();
    s.push(".grovr-tmp");
    let tmp = PathBuf::from(s);
    let r = (|| {
        let mut src = File::open(path)?;
        let t = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&tmp)?;
        let mut out = BufWriter::with_capacity(1 << 20, t);
        let n = build(&mut src, &mut out)?;
        let mut f = out.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
        if f.metadata()?.len() != n || read_at(&mut f, tag_at, tag.len() as u64)? != tag { return bad("the new file didn't check out"); }
        Ok(())
    })();
    if let Err(e) = r { let _ = std::fs::remove_file(&tmp); return Err(e); }
    swap_in(path, &tmp).map_err(std::io::Error::other)
}

fn new_tag() -> Tag { Tag { ver: 3, frames: Vec::new(), rest: Vec::new() } }

pub fn write_mp3(path: &Path, e: &Edit) -> Result<(), String> { mp3(path, e).map_err(|x| x.to_string()) }
pub fn write_wav(path: &Path, e: &Edit) -> Result<(), String> { chunked(path, e, false).map_err(|x| x.to_string()) }
pub fn write_aiff(path: &Path, e: &Edit) -> Result<(), String> { chunked(path, e, true).map_err(|x| x.to_string()) }
pub fn write_dsf(path: &Path, e: &Edit) -> Result<(), String> { dsf(path, e).map_err(|x| x.to_string()) }

/// MPEG audio / ADTS: the tag at the start, the audio after it, maybe an ID3v1 tag in the last 128 bytes.
fn mp3(path: &Path, e: &Edit) -> R<()> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let head = read_at(&mut f, 0, len.min(10))?;
    let (old, start) = if head.starts_with(b"ID3") {
        let Some(l) = tag_len(&head) else { return bad("this file's ID3 tag is of a version Grovr doesn't know") };
        if l > len { return bad("this file's ID3 tag is damaged (longer than the file)"); }
        (Some(parse(&read_at(&mut f, 0, l)?)), l)
    } else { (None, 0) };
    let mut v1 = read_v1(&mut f, len, start)?;
    drop(f);
    let mut tag = old.unwrap_or_else(new_tag);
    apply(&mut tag, e);
    if let Some(t) = &mut v1 { v1_update(t, e); }
    let fb = frame_bytes(&tag);
    if start == 0 && fb.is_empty() { return v1.map_or(Ok(()), |t| in_place(path, &[(len - 128, &t[..])])); } // no empty tag for a file that had none
    if start > 0 && 10 + fb.len() as u64 <= start {
        let tb = tag_bytes(tag.ver, &fb, start)?;
        let mut w = vec![(0, &tb[..])];
        if let Some(t) = &v1 { w.push((len - 128, &t[..])); }
        return in_place(path, &w);
    }
    let tb = tag_bytes(tag.ver, &fb, grown(fb.len()))?;
    let end = if v1.is_some() { len - 128 } else { len };
    via_tmp(path, 0, &tb, |src, out| {
        out.write_all(&tb)?;
        copy(src, out, start, end - start)?;
        if let Some(t) = &v1 { out.write_all(t)?; }
        Ok(tb.len() as u64 + len - start)
    })
}

/// WAV (RIFF, little-endian) and AIFF / AIFC (FORM, big-endian): the tag in its own chunk, made at the end if missing.
fn chunked(path: &Path, e: &Edit, aiff: bool) -> R<()> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let h = read_at(&mut f, 0, len.min(12))?;
    let ok = h.len() == 12 && if aiff { &h[0..4] == b"FORM" && (&h[8..12] == b"AIFF" || &h[8..12] == b"AIFC") } else { &h[0..4] == b"RIFF" && &h[8..12] == b"WAVE" };
    if !ok { return bad(if h.starts_with(b"RF64") || h.starts_with(b"BW64") { "WAV files over 4 GB (RF64) aren't supported" } else if aiff { "not an AIFF file" } else { "not a WAV file" }); }
    let num = |b: &[u8]| { let a = b.try_into().unwrap(); (if aiff { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) }) as u64 };
    let bytes = |n: u64| if aiff { (n as u32).to_be_bytes() } else { (n as u32).to_le_bytes() };
    // the chunks: (id, header offset, data size)
    let mut cs: Vec<([u8; 4], u64, u64)> = Vec::new();
    let (mut pos, mut end) = (12u64, (8 + num(&h[4..8])).min(len));
    while pos + 8 <= end {
        let ch = read_at(&mut f, pos, 8)?;
        let size = num(&ch[4..8]);
        if pos + 8 + size > len { return bad("the file looks cut short or damaged"); }
        cs.push((ch[0..4].try_into().unwrap(), pos, size));
        pos += 8 + size + (size & 1);
        // a chunk past the header's size: the size was wrong (it is rewritten), trust the chunks
        if pos > end { end = len; }
    }
    let body_end = pos.min(len); // what follows (an ID3v1 tag, junk) is kept after the container
    let mut v1 = read_v1(&mut f, len, body_end)?;
    let i3 = cs.iter().position(|c| c.0.eq_ignore_ascii_case(b"id3 "));
    let old = match i3 { Some(i) => read_tag(&mut f, cs[i].1 + 8, cs[i].2)?, None => None };
    // WAV's LIST/INFO items follow the edit too (Explorer and ffmpeg read them)
    let mut info: Vec<(usize, Vec<u8>)> = Vec::new();
    if !aiff {
        for (i, c) in cs.iter().enumerate() {
            if &c.0 != b"LIST" || c.2 < 4 { continue; }
            let d = read_at(&mut f, c.1 + 8, c.2)?;
            if &d[..4] != b"INFO" { continue; }
            let n = info_update(&d, e);
            if n != d { info.push((i, n)); }
        }
    }
    drop(f);
    let mut tag = old.unwrap_or_else(new_tag);
    apply(&mut tag, e);
    if let Some(t) = &mut v1 { v1_update(t, e); }
    let fb = frame_bytes(&tag);
    let make = i3.is_some() || !fb.is_empty(); // no empty tag for a file that had none
    if !make && info.is_empty() { return v1.map_or(Ok(()), |t| in_place(path, &[(len - 128, &t[..])])); }
    if let Some(i) = i3 {
        let (_, at, size) = cs[i];
        if info.is_empty() && 10 + fb.len() as u64 <= size {
            let tb = tag_bytes(tag.ver, &fb, size)?;
            let mut w = vec![(at + 8, &tb[..])];
            if let Some(t) = &v1 { w.push((len - 128, &t[..])); }
            return in_place(path, &w);
        }
    }
    let tb = if make { tag_bytes(tag.ver, &fb, grown(fb.len()))? } else { Vec::new() };
    let data = |i: usize| if Some(i) == i3 { Some(&tb[..]) } else { info.iter().find(|x| x.0 == i).map(|x| &x.1[..]) };
    let size = |i: usize| data(i).map_or(cs[i].2, |d| d.len() as u64);
    let mut body = 4 + (0..cs.len()).map(|i| 8 + size(i) + (size(i) & 1)).sum::<u64>();
    let mut tag_at = 12 + 8 + (0..i3.unwrap_or(cs.len())).map(|i| 8 + size(i) + (size(i) & 1)).sum::<u64>();
    if i3.is_none() && make { tag_at = 8 + body + 8; body += 8 + tb.len() as u64; }
    if body > u32::MAX as u64 { return bad("the file would grow past 4 GB"); }
    via_tmp(path, tag_at, &tb, |src, out| {
        out.write_all(&h[0..4])?;
        out.write_all(&bytes(body))?;
        out.write_all(&h[8..12])?;
        for (i, &(id, at, n)) in cs.iter().enumerate() {
            let s = size(i);
            out.write_all(&id)?;
            out.write_all(&bytes(s))?;
            match data(i) { Some(d) => out.write_all(d)?, None => copy(src, out, at + 8, n)? }
            if s & 1 == 1 { out.write_all(&[0])?; } // word alignment (also when the original's last pad byte was missing)
        }
        if i3.is_none() && make {
            out.write_all(if aiff { b"ID3 " } else { b"id3 " })?;
            out.write_all(&bytes(tb.len() as u64))?;
            out.write_all(&tb)?;
        }
        let tail_end = if v1.is_some() { len - 128 } else { len };
        copy(src, out, body_end, tail_end - body_end)?;
        if let Some(t) = &v1 { out.write_all(t)?; }
        Ok(8 + body + len - body_end)
    })
}

/// A LIST/INFO chunk's data with the edited items set, added or removed; other items kept as they are.
fn info_update(d: &[u8], e: &Edit) -> Vec<u8> {
    let (mut items, mut i): (Vec<([u8; 4], Vec<u8>)>, usize) = (Vec::new(), 4);
    while i + 8 <= d.len() {
        let n = u32::from_le_bytes(d[i + 4..i + 8].try_into().unwrap()) as usize;
        items.push((d[i..i + 4].try_into().unwrap(), d[i + 8..(i + 8 + n).min(d.len())].to_vec()));
        i += 8 + n + (n & 1);
    }
    let track = e.track.map(|(n, _)| if n > 0 { n.to_string() } else { String::new() });
    for (id, v) in [(b"INAM", &e.title), (b"IART", &e.artist), (b"IPRD", &e.album), (b"ICRD", &e.year), (b"IGNR", &e.genre), (b"ITRK", &track), (b"ICMT", &e.comment)] {
        let Some(s) = v else { continue };
        let at = items.iter().position(|x| &x.0 == id);
        items.retain(|x| &x.0 != id);
        // UTF-8, null-terminated: what ffmpeg reads and writes
        if !s.trim().is_empty() { items.insert(at.unwrap_or(items.len()), (*id, [s.trim().as_bytes(), &[0u8][..]].concat())); }
    }
    let mut o = b"INFO".to_vec();
    for (id, v) in items {
        o.extend_from_slice(&id);
        o.extend_from_slice(&(v.len() as u32).to_le_bytes());
        o.extend_from_slice(&v);
        if v.len() & 1 == 1 { o.push(0); }
    }
    o
}

/// DSF: the header ("DSD ", 28 bytes) holds the file's size and where the tag starts; the tag comes after the audio.
fn dsf(path: &Path, e: &Edit) -> R<()> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut h = read_at(&mut f, 0, len.min(28))?;
    if h.len() < 28 || &h[0..4] != b"DSD " { return bad("not a DSF file"); }
    let u64at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let fmt = read_at(&mut f, 28, 12)?;
    let data_at = 28 + u64at(&fmt, 4);
    let dh = read_at(&mut f, data_at, 12)?;
    if &fmt[0..4] != b"fmt " || &dh[0..4] != b"data" { return bad("this DSF file's layout is unusual"); }
    let data_end = data_at + u64at(&dh, 4);
    let ptr = u64at(&h, 20);
    let at = if ptr > 0 { ptr } else { len };
    if at < data_end || at > len { return bad("this DSF file looks damaged"); }
    let old = if ptr > 0 { read_tag(&mut f, at, len - at)? } else { None };
    drop(f);
    let had = old.is_some();
    let mut tag = old.unwrap_or_else(new_tag);
    apply(&mut tag, e);
    let fb = frame_bytes(&tag);
    if !had && fb.is_empty() { return Ok(()); }
    if had && 10 + fb.len() as u64 <= len - at {
        let tb = tag_bytes(tag.ver, &fb, len - at)?;
        h[12..20].copy_from_slice(&len.to_le_bytes()); // in case it was wrong
        return in_place(path, &[(0, &h[..]), (at, &tb[..])]);
    }
    let tb = tag_bytes(tag.ver, &fb, grown(fb.len()))?;
    h[12..20].copy_from_slice(&(at + tb.len() as u64).to_le_bytes());
    h[20..28].copy_from_slice(&at.to_le_bytes());
    via_tmp(path, at, &tb, |src, out| {
        out.write_all(&h)?;
        copy(src, out, 28, at - 28)?;
        out.write_all(&tb)?;
        Ok(at + tb.len() as u64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("grovr-id3-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn all() -> Edit {
        Edit { title: Some("テスト・タイトル 2".into()), artist: Some("Artist ✓".into()), album: Some("アルバム".into()), album_artist: Some("AA".into()),
            year: Some("2024-05-01".into()), track: Some((3, 12)), disc: Some((1, 2)), genre: Some("Anime".into()), composer: Some("作曲".into()),
            comment: Some("a comment".into()), cover: Some(Some(b"\x89PNG fake".to_vec())) }
    }
    fn tag_of(b: &[u8], at: usize) -> Tag { parse(&b[at..at + tag_len(&b[at..]).unwrap() as usize]) }
    fn frame<'a>(t: &'a Tag, id: &[u8; 4]) -> Option<&'a [u8]> { t.frames.iter().find(|f| &f.id == id).map(|f| &f.data[..]) }

    #[test]
    fn mp3_roundtrip() {
        let p = dir("mp3").join("a.mp3");
        let audio: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        let mut v1 = [0u8; 128];
        v1[..3].copy_from_slice(b"TAG");
        std::fs::write(&p, [&audio[..], &v1].concat()).unwrap();
        write_mp3(&p, &all()).unwrap();
        let once = std::fs::read(&p).unwrap();
        let t = tag_of(&once, 0);
        assert_eq!(t.ver, 3);
        assert_eq!(frame(&t, b"TIT2").unwrap(), &text(3, "テスト・タイトル 2")[..]);
        assert_eq!(frame(&t, b"TYER").unwrap(), &text(3, "2024")[..]);
        assert_eq!(frame(&t, b"TDAT").unwrap(), &text(3, "0105")[..]);
        assert_eq!(frame(&t, b"TRCK").unwrap(), &text(3, "3/12")[..]);
        let l = tag_len(&once).unwrap() as usize;
        assert_eq!(&once[l..l + audio.len()], &audio[..]);
        let v1n = &once[once.len() - 128..];
        assert_eq!(&v1n[3..6], b"\0\0\0"); // a Japanese title can't be Latin-1: left blank
        assert_eq!((v1n[125], v1n[126], v1n[127]), (0, 3, 145));
        write_mp3(&p, &all()).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), once, "the same edit twice gives the same file");
        // removing everything leaves an empty tag in place, same size
        let rm = Edit { title: Some("".into()), artist: Some("".into()), album: Some("".into()), album_artist: Some("".into()), year: Some("".into()),
            track: Some((0, 0)), disc: Some((0, 0)), genre: Some("".into()), composer: Some("".into()), comment: Some("".into()), cover: Some(None) };
        write_mp3(&p, &rm).unwrap();
        let b = std::fs::read(&p).unwrap();
        assert_eq!(b.len(), once.len());
        assert!(tag_of(&b, 0).frames.is_empty());
    }

    #[test]
    fn reads_unsync_and_plain_24_sizes() {
        // 2.3 with the whole tag unsynchronised: FF E0 in the text is stored as FF 00 E0
        let data = [1u8, 0xff, 0xfe, b'a', 0];
        let mut fr = b"TIT2".to_vec();
        fr.extend_from_slice(&5u32.to_be_bytes());
        fr.extend_from_slice(&[0, 0, 1, 0xff, 0x00, 0xfe, b'a', 0]);
        let mut t = vec![b'I', b'D', b'3', 3, 0, 0x80];
        t.extend_from_slice(&syncsafe_bytes(fr.len()));
        t.extend_from_slice(&fr);
        let p = parse(&t);
        assert_eq!(p.frames[0].data, data);
        // 2.4 with a plain (not syncsafe) size of 300 bytes
        let mut fr = b"TXXX".to_vec();
        fr.extend_from_slice(&300u32.to_be_bytes());
        fr.extend_from_slice(&[0, 0]);
        fr.extend(std::iter::repeat(b'x').take(300));
        fr.extend_from_slice(b"TIT2\0\0\0\x02\0\0\x03y");
        let mut t = vec![b'I', b'D', b'3', 4, 0, 0];
        t.extend_from_slice(&syncsafe_bytes(fr.len()));
        t.extend_from_slice(&fr);
        let p = parse(&t);
        assert_eq!(p.frames.len(), 2);
        assert_eq!(p.frames[1].data, b"\x03y");
        // 2.3 with an iTunes "PRV " frame, then junk in the padding: both kept
        let fr = b"PRV \0\0\0\x02\0\0abTALB\0\0\0\x02\0\0\0xjunk\0\0".to_vec();
        let mut t = vec![b'I', b'D', b'3', 3, 0, 0];
        t.extend_from_slice(&syncsafe_bytes(fr.len()));
        t.extend_from_slice(&fr);
        let p = parse(&t);
        assert_eq!((p.frames.len(), &p.frames[0].id, &p.rest[..]), (2, b"PRV ", &b"junk"[..]));
        assert_eq!(frame_bytes(&p), [&fr[12..24], &fr[..12], b"junk"].concat());
    }

    #[test]
    fn wav_and_aiff_chunks() {
        for aiff in [false, true] {
            let p = dir("wav").join(if aiff { "a.aiff" } else { "a.wav" });
            let n = |x: u32| if aiff { x.to_be_bytes() } else { x.to_le_bytes() };
            let mut b = if aiff { b"FORM\0\0\0\0AIFF".to_vec() } else { b"RIFF\0\0\0\0WAVE".to_vec() };
            b.extend_from_slice(b"fmt ");
            b.extend_from_slice(&n(3));
            b.extend_from_slice(&[1, 2, 3, 0]);
            b.extend_from_slice(b"data");
            b.extend_from_slice(&n(5));
            b.extend_from_slice(&[9, 8, 7, 6, 5]); // odd and last: no pad byte
            if !aiff { b.extend_from_slice(&[0]); b.extend_from_slice(b"LIST\x12\0\0\0INFOINAM\x06\0\0\0old\0\0\0"); }
            let sz = b.len() as u32 - 8;
            b[4..8].copy_from_slice(&n(sz));
            std::fs::write(&p, &b).unwrap();
            let w = |e: &Edit| if aiff { write_aiff(&p, e) } else { write_wav(&p, e) };
            w(&all()).unwrap();
            let once = std::fs::read(&p).unwrap();
            let size = if aiff { u32::from_be_bytes(once[4..8].try_into().unwrap()) } else { u32::from_le_bytes(once[4..8].try_into().unwrap()) };
            assert_eq!(size as usize, once.len() - 8);
            assert_eq!(&once[20..24], &[1, 2, 3, 0]);
            assert_eq!(&once[32..37], &[9, 8, 7, 6, 5]);
            let i = once.windows(4).position(|x| x.eq_ignore_ascii_case(b"id3 ")).unwrap();
            assert_eq!(frame(&tag_of(&once, i + 8), b"TALB").unwrap(), &text(3, "アルバム")[..]);
            if !aiff {
                let i = once.windows(4).position(|x| x == b"INAM").unwrap();
                let n = u32::from_le_bytes(once[i + 4..i + 8].try_into().unwrap()) as usize;
                assert_eq!(&once[i + 8..i + 8 + n], [all().title.unwrap().as_bytes(), &[0u8][..]].concat());
            }
            w(&all()).unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), once);
        }
    }

    #[test]
    fn dsf_tag_at_end() {
        let p = dir("dsf").join("a.dsf");
        let mut b = b"DSD \x1c\0\0\0\0\0\0\0".to_vec();
        b.extend_from_slice(&[0; 16]);
        b.extend_from_slice(b"fmt \x34\0\0\0\0\0\0\0");
        b.extend_from_slice(&[0; 40]);
        b.extend_from_slice(b"data\x14\0\0\0\0\0\0\0");
        b.extend_from_slice(&[0x69; 8]);
        let l = b.len() as u64;
        b[12..20].copy_from_slice(&l.to_le_bytes());
        std::fs::write(&p, &b).unwrap();
        write_dsf(&p, &all()).unwrap();
        let once = std::fs::read(&p).unwrap();
        assert_eq!(u64::from_le_bytes(once[12..20].try_into().unwrap()), once.len() as u64);
        assert_eq!(u64::from_le_bytes(once[20..28].try_into().unwrap()), l);
        assert_eq!(&once[28..l as usize], &b[28..]);
        assert!(frame(&tag_of(&once, l as usize), b"APIC").is_some());
        write_dsf(&p, &all()).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), once);
    }

    /// The real-file matrix: GROVR_ID3_IN holds sample files (and cover.jpg), GROVR_ID3_OUT gets `stem__case.ext` per
    /// case (GROVR_ID3_CASES picks some), checked afterwards with mutagen / ffprobe / ffmpeg. Each case is also written
    /// twice to check it repeats.
    #[test]
    fn samples() {
        let (Ok(inp), Ok(out)) = (std::env::var("GROVR_ID3_IN"), std::env::var("GROVR_ID3_OUT")) else { return };
        let cover = std::fs::read(Path::new(&inp).join("cover.jpg")).unwrap();
        let rm = Edit { title: Some("".into()), artist: Some("".into()), album: Some("".into()), album_artist: Some("".into()), year: Some("".into()),
            track: Some((0, 0)), disc: Some((0, 0)), genre: Some("".into()), composer: Some("".into()), comment: Some("".into()), cover: Some(None) };
        let cases = [
            ("one", Edit { title: Some("新しいタイトル".into()), ..Default::default() }),
            ("all", Edit { cover: Some(Some(cover.clone())), ..all() }),
            ("year", Edit { year: Some("1999".into()), track: Some((7, 0)), ..Default::default() }),
            ("rm", rm),
            ("long", Edit { comment: Some("長い".repeat(3000)), ..Default::default() }),
            ("nocover", Edit { cover: Some(None), ..Default::default() }),
        ];
        let mut fails = Vec::new();
        for f in std::fs::read_dir(&inp).unwrap() {
            let p = f.unwrap().path();
            let ext = p.extension().unwrap().to_str().unwrap().to_ascii_lowercase();
            if ext == "jpg" { continue; }
            for (name, e) in &cases {
                if std::env::var("GROVR_ID3_CASES").map_or(false, |c| !c.split(',').any(|c| c == *name)) { continue; }
                let o = Path::new(&out).join(format!("{}__{name}.{ext}", p.file_stem().unwrap().to_str().unwrap()));
                std::fs::copy(&p, &o).unwrap();
                if let Err(x) = super::super::write(&o, e) { fails.push(format!("{}: {x}", o.display())); continue; }
                let once = std::fs::read(&o).unwrap();
                super::super::write(&o, e).unwrap();
                if std::fs::read(&o).unwrap() != once { fails.push(format!("{}: a second write changed the file", o.display())); }
                // Grovr's own reader (symphonia) sees the new tag, unless it already gave up on the original's (it drops a
                // whole tag over one frame it doesn't like, e.g. iTunes' "PRV ")
                let grovr = |path: &Path, b: &[u8]| {
                    let at = match ext.as_str() {
                        "dsf" => u64::from_le_bytes(b[20..28].try_into().unwrap()),
                        "wav" | "aiff" => b.windows(4).rposition(|x| x.eq_ignore_ascii_case(b"id3 ")).map_or(0, |i| i as u64 + 8),
                        _ => 0,
                    };
                    let mut i = crate::dec::Info::default();
                    let tagged = b.get(at as usize..at as usize + 3) == Some(b"ID3");
                    (tagged, (tagged && crate::dec::tags::id3v2_at(path, at, &mut i)).then_some(i))
                };
                let (tagged, before) = grovr(&p, &std::fs::read(&p).unwrap());
                if *name == "all" && !(tagged && before.is_none()) {
                    let i = grovr(&o, &once).1.unwrap_or_default();
                    // (not the year: dec::tags lets an original-date frame that comes first win, as the Roxy Music DSF's TORY)
                    let got = (i.title.as_str(), i.album.as_str(), i.track, i.art.as_deref() == Some(&cover[..]));
                    if got != ("テスト・タイトル 2", "アルバム", 3, true) { fails.push(format!("{}: Grovr reads {got:?}", o.display())); }
                }
                println!("{} {} -> {}", o.display(), std::fs::metadata(&p).unwrap().len(), once.len());
            }
        }
        assert!(fails.is_empty(), "{fails:#?}");
    }
}
