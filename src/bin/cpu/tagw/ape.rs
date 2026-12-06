//! APEv2 for Monkey's Audio, WavPack, Musepack, TAK, OptimFROG and TTA: one tag at the very end of the file
//! (header + items + footer), before an ID3v1 tag when there is one. Only the end of the file ever changes, so the
//! new end is written in place over the old one: the audio before the tag is never rewritten, even for huge files.
use super::Edit;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// One tag item, kept as its raw bytes (length, flags, key, NUL, value) so items the edit doesn't name stay exact.
struct Item { key: String, raw: Vec<u8> }

/// The bigger tags Grovr's own reader (dec::tags::apev2) refuses, so writing one would lose every field.
const MAX_TAG: usize = 64 << 20;

/// ID3v1 genre numbers (as mutagen lists them); only used to keep an ID3v1 tag's genre byte in step.
const GENRES: &str = "Blues|Classic Rock|Country|Dance|Disco|Funk|Grunge|Hip-Hop|Jazz|Metal|New Age|Oldies|Other|Pop|R&B|Rap|Reggae|Rock|Techno|Industrial|Alternative|Ska|Death Metal|Pranks|Soundtrack|Euro-Techno|Ambient|Trip-Hop|Vocal|Jazz+Funk|Fusion|Trance|Classical|Instrumental|Acid|House|Game|Sound Clip|Gospel|Noise|Alt. Rock|Bass|Soul|Punk|Space|Meditative|Instrumental Pop|Instrumental Rock|Ethnic|Gothic|Darkwave|Techno-Industrial|Electronic|Pop-Folk|Eurodance|Dream|Southern Rock|Comedy|Cult|Gangsta Rap|Top 40|Christian Rap|Pop/Funk|Jungle|Native American|Cabaret|New Wave|Psychedelic|Rave|Showtunes|Trailer|Lo-Fi|Tribal|Acid Punk|Acid Jazz|Polka|Retro|Musical|Rock & Roll|Hard Rock|Folk|Folk-Rock|National Folk|Swing|Fast-Fusion|Bebop|Latin|Revival|Celtic|Bluegrass|Avantgarde|Gothic Rock|Progressive Rock|Psychedelic Rock|Symphonic Rock|Slow Rock|Big Band|Chorus|Easy Listening|Acoustic|Humour|Speech|Chanson|Opera|Chamber Music|Sonata|Symphony|Booty Bass|Primus|Porn Groove|Satire|Slow Jam|Club|Tango|Samba|Folklore|Ballad|Power Ballad|Rhythmic Soul|Freestyle|Duet|Punk Rock|Drum Solo|A Cappella|Euro-House|Dance Hall|Goa|Drum & Bass|Club-House|Hardcore|Terror|Indie|BritPop|Afro-Punk|Polsk Punk|Beat|Christian Gangsta Rap|Heavy Metal|Black Metal|Crossover|Contemporary Christian|Christian Rock|Merengue|Salsa|Thrash Metal|Anime|JPop|Synthpop|Abstract|Art Rock|Baroque|Bhangra|Big Beat|Breakbeat|Chillout|Downtempo|Dub|EBM|Eclectic|Electro|Electroclash|Emo|Experimental|Garage|Global|IDM|Illbient|Industro-Goth|Jam Band|Krautrock|Leftfield|Lounge|Math Rock|New Romantic|Nu-Breakz|Post-Punk|Post-Rock|Psytrance|Shoegaze|Space Rock|Trop Rock|World Music|Neoclassical|Audiobook|Audio Theatre|Neue Deutsche Welle|Podcast|Indie Rock|G-Funk|Dubstep|Garage Rock|Psybient";

/// A key with case, spaces and punctuation dropped, so "Album Artist", "ALBUMARTIST" and "album_artist" all match.
fn norm(k: &str) -> String { k.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect() }

fn le(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }

fn item(key: &str, flags: u32, val: &[u8]) -> Item {
    let mut raw = Vec::with_capacity(9 + key.len() + val.len());
    raw.extend_from_slice(&(val.len() as u32).to_le_bytes());
    raw.extend_from_slice(&flags.to_le_bytes());
    raw.extend_from_slice(key.as_bytes());
    raw.push(0);
    raw.extend_from_slice(val);
    Item { key: key.into(), raw }
}

/// 32 bytes of header or footer (they differ only in the flags).
fn frame(size: u32, count: u32, flags: u32) -> [u8; 32] {
    let mut h = [0u8; 32];
    h[..8].copy_from_slice(b"APETAGEX");
    h[8..12].copy_from_slice(&2000u32.to_le_bytes());
    h[12..16].copy_from_slice(&size.to_le_bytes());
    h[16..20].copy_from_slice(&count.to_le_bytes());
    h[20..24].copy_from_slice(&flags.to_le_bytes());
    h
}

/// The old end of the file: where the APE tag (or, without one, the ID3v1 tag / the end) starts, its items and the
/// ID3v1 tag. Anything unexpected is an error rather than a guess, since a wrong guess would cut into the audio.
fn read_tail(f: &mut File, len: u64) -> Result<(u64, Vec<Item>, Option<[u8; 128]>), String> {
    let io = |e: std::io::Error| format!("couldn't read the file: {e}");
    let mut at = |pos: u64, n: usize| -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; n];
        f.seek(SeekFrom::Start(pos)).map_err(io)?;
        f.read_exact(&mut b).map_err(io)?;
        Ok(b)
    };
    // a footer right at the end rules out ID3v1 (its last 128 bytes may just happen to start with "TAG")
    let mut end = len;
    let mut v1 = None;
    let footer_at_end = len >= 32 && at(len - 32, 8)? == b"APETAGEX";
    if !footer_at_end && len >= 128 {
        let t = at(len - 128, 128)?;
        if &t[..3] == b"TAG" {
            if len >= 128 + 227 && at(len - 128 - 227, 4)? == b"TAG+" { return Err("this file has an extended ID3v1 (TAG+) tag, which Grovr can't keep in step".into()); }
            v1 = Some(<[u8; 128]>::try_from(&t[..]).unwrap());
            end = len - 128;
        }
    }
    if end >= 15 && matches!(&at(end - 9, 9)?[..], b"LYRICS200" | b"LYRICSEND") {
        return Err("this file has a Lyrics3 tag, which Grovr can't keep in place".into());
    }
    if end < 32 { return Ok((end, vec![], v1)); }
    let foot = at(end - 32, 32)?;
    if &foot[..8] != b"APETAGEX" { return Ok((end, vec![], v1)); }
    let (ver, size, count, flags) = (le(&foot, 8), le(&foot, 12) as u64, le(&foot, 16), le(&foot, 20));
    if !matches!(ver, 1000 | 2000) || size < 32 || size > end || size as usize > 1 << 30 { return Err("the APE tag is damaged".into()); }
    let items_at = end - size;
    let body = at(items_at, size as usize - 32)?;
    // the header is optional (APEv1 never has one); only claim the bytes before the items when they really are one
    let start = if ver == 2000 && flags & 0x8000_0000 != 0 && items_at >= 32 && at(items_at - 32, 8)? == b"APETAGEX" { items_at - 32 } else { items_at };
    let mut items = Vec::with_capacity(count as usize);
    let mut p = 0usize;
    for _ in 0..count {
        let bad = || "the APE tag is damaged".to_string();
        if p + 8 > body.len() { return Err(bad()); }
        let vlen = le(&body, p) as usize;
        let kz = body[p + 8..].iter().position(|&c| c == 0).ok_or_else(bad)?;
        let stop = p + 8 + kz + 1 + vlen;
        if stop > body.len() { return Err(bad()); }
        items.push(Item { key: String::from_utf8_lossy(&body[p + 8..p + 8 + kz]).into_owned(), raw: body[p..stop].to_vec() });
        p = stop;
    }
    Ok((start, items, v1))
}

/// Removes every item whose key is one of `names` (normalised) and puts `new` where the first of them was, else at
/// the end; keeping the place is what makes a repeated write give the same bytes.
fn put(items: &mut Vec<Item>, names: &[&str], new: Option<Item>) {
    let at = items.iter().position(|it| names.contains(&norm(&it.key).as_str()));
    items.retain(|it| !names.contains(&norm(&it.key).as_str()));
    if let Some(n) = new { items.insert(at.unwrap_or(items.len()).min(items.len()), n); }
}

fn text(items: &mut Vec<Item>, key: &str, names: &[&str], v: &Option<String>) {
    if let Some(v) = v { put(items, names, (!v.is_empty()).then(|| item(key, 0, v.as_bytes()))); }
}

fn pair(n: u32, t: u32) -> String { if t == 0 { n.to_string() } else { format!("{n}/{t}") } }

/// Keeps an ID3v1 tag from contradicting the new APE tag: its fields get the same values, in Latin-1 ('?' for what
/// Latin-1 can't show) and cut to the field's width.
fn update_v1(t: &mut [u8; 128], e: &Edit) {
    let set = |t: &mut [u8; 128], r: std::ops::Range<usize>, s: &str| {
        let w = r.len();
        let b: Vec<u8> = s.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'?' }).take(w).collect();
        t[r.clone()].fill(0);
        t[r.start..r.start + b.len()].copy_from_slice(&b);
    };
    if let Some(v) = &e.title { set(t, 3..33, v); }
    if let Some(v) = &e.artist { set(t, 33..63, v); }
    if let Some(v) = &e.album { set(t, 63..93, v); }
    if let Some(v) = &e.year { set(t, 93..97, v); }
    // ID3v1.1: a track number takes the comment's last two bytes (a zero, then the number)
    if let Some((n, _)) = e.track {
        if (1..=255).contains(&n) { t[125] = 0; t[126] = n as u8; } else if t[125] == 0 { t[126] = 0; }
    }
    if let Some(v) = &e.comment { let w = if t[125] == 0 && t[126] != 0 { 125 } else { 127 }; set(t, 97..w, v); }
    if let Some(g) = &e.genre { t[127] = GENRES.split('|').position(|x| !g.is_empty() && norm(x) == norm(g)).map_or(255, |i| i as u8); }
}

pub fn write(path: &Path, e: &Edit) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("couldn't open the file for writing: {e}"))?;
    let mtime = f.metadata().and_then(|m| m.modified()).ok();
    let len = f.seek(SeekFrom::End(0)).map_err(|e| format!("couldn't read the file: {e}"))?;
    let (start, mut items, v1) = read_tail(&mut f, len)?;
    let mut old = vec![0u8; (len - start) as usize];
    f.seek(SeekFrom::Start(start)).and_then(|_| f.read_exact(&mut old)).map_err(|e| format!("couldn't read the file: {e}"))?;
    let before: Vec<Vec<u8>> = items.iter().map(|i| i.raw.clone()).collect();

    text(&mut items, "Title", &["title"], &e.title);
    text(&mut items, "Artist", &["artist"], &e.artist);
    text(&mut items, "Album", &["album"], &e.album);
    text(&mut items, "Album Artist", &["albumartist"], &e.album_artist);
    // "Date" too: the reader takes whichever of Year / Date comes first, so a stale one would win half the time
    text(&mut items, "Year", &["year", "date"], &e.year);
    // separate totals would contradict the "n/t" written here
    if let Some((n, t)) = e.track { put(&mut items, &["track", "tracknumber", "tracktotal", "totaltracks"], (n > 0).then(|| item("Track", 0, pair(n, t).as_bytes()))); }
    if let Some((n, t)) = e.disc { put(&mut items, &["disc", "discnumber", "disctotal", "totaldiscs"], (n > 0).then(|| item("Disc", 0, pair(n, t).as_bytes()))); }
    text(&mut items, "Genre", &["genre"], &e.genre);
    text(&mut items, "Composer", &["composer"], &e.composer);
    text(&mut items, "Comment", &["comment"], &e.comment);
    if let Some(c) = &e.cover {
        // binary item (flags bits 1-2 = 1): a file name, NUL, then the picture
        let new = c.as_ref().filter(|b| !b.is_empty()).map(|b| {
            let name: &[u8] = if b.starts_with(b"\x89PNG") { b"cover.png\0" } else { b"cover.jpg\0" };
            item("Cover Art (Front)", 2, &[name, &b[..]].concat())
        });
        put(&mut items, &["coverartfront"], new);
    }
    let mut v1n = v1;
    if let Some(t) = &mut v1n { update_v1(t, e); }
    // nothing actually changes (say, removing a field that isn't there): leave the file, an APEv1 tag included, alone
    if items.iter().map(|i| &i.raw).eq(before.iter()) && v1n == v1 { return Ok(()); }

    let mut new = Vec::new();
    if !items.is_empty() {
        let body: usize = items.iter().map(|i| i.raw.len()).sum();
        if body + 64 > MAX_TAG { return Err("the tags (with the cover) are too big for an APE tag; try a smaller cover".into()); }
        let (size, count) = (body as u32 + 32, items.len() as u32);
        new.extend_from_slice(&frame(size, count, 0xA000_0000)); // has a header, this is the header
        for i in &items { new.extend_from_slice(&i.raw); }
        new.extend_from_slice(&frame(size, count, 0x8000_0000)); // has a header, this is the footer
    }
    if let Some(t) = &v1n { new.extend_from_slice(t); }

    // write the new end, cut the file to it, read it back; on any failure put the old end back
    let put_end = |f: &mut File, b: &[u8]| -> std::io::Result<()> {
        f.seek(SeekFrom::Start(start))?;
        f.write_all(b)?;
        f.set_len(start + b.len() as u64)?;
        f.sync_all()?;
        let mut chk = vec![0u8; b.len()];
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut chk)?;
        if chk != b || f.seek(SeekFrom::End(0))? != start + b.len() as u64 { return Err(std::io::Error::other("read back differs")); }
        Ok(())
    };
    if let Err(err) = put_end(&mut f, &new) {
        let _ = put_end(&mut f, &old);
        return Err(format!("couldn't write the tags: {err}"));
    }
    // keep the original timestamp, as swap_in does for the other writers
    if let Some(t) = mtime { let _ = f.set_modified(t); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dec::{tags, Info};

    fn tmp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("grovr_ape_test_{}_{name}", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        p
    }
    fn audio() -> Vec<u8> { (0..5000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect() }
    fn info(p: &Path) -> Info { let mut i = Info::default(); assert!(tags::apev2(p, &mut i)); i }
    fn keys(p: &Path) -> Vec<(String, Vec<u8>)> {
        let mut f = File::open(p).unwrap();
        let len = f.metadata().unwrap().len();
        read_tail(&mut f, len).unwrap().1.into_iter().map(|i| { let k = i.key.len(); (i.key, i.raw[8 + k + 1..].to_vec()) }).collect()
    }
    fn tag(items: &[(&str, &[u8], u32)], ver: u32) -> Vec<u8> {
        let body: Vec<u8> = items.iter().flat_map(|(k, v, fl)| item(k, *fl, v).raw).collect();
        let mut foot = frame(body.len() as u32 + 32, items.len() as u32, 0);
        foot[8..12].copy_from_slice(&ver.to_le_bytes());
        [body, foot.to_vec()].concat()
    }
    fn all() -> Edit {
        Edit { title: Some("夜に駆ける".into()), artist: Some("YOASOBI".into()), album: Some("THE BOOK".into()), album_artist: Some("YOASOBI".into()),
            year: Some("2021-01-06".into()), track: Some((3, 12)), disc: Some((1, 2)), genre: Some("J-Pop".into()), composer: Some("Ayase".into()),
            comment: Some("テスト comment".into()), cover: Some(Some(b"\xff\xd8\xff\xe0 fake jpeg".to_vec())) }
    }

    #[test]
    fn append_and_repeat() {
        let a = audio();
        let p = tmp("plain.wv", &a);
        write(&p, &all()).unwrap();
        let b1 = std::fs::read(&p).unwrap();
        assert_eq!(&b1[..a.len()], &a[..]);
        let i = info(&p);
        assert_eq!((i.title.as_str(), i.year.as_str(), i.track, i.disc), ("夜に駆ける", "2021", 3, 1));
        assert_eq!(i.art.as_deref(), Some(&b"\xff\xd8\xff\xe0 fake jpeg"[..]));
        write(&p, &all()).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b1);
        // removing everything removes the tag itself
        let none = Edit { title: Some("".into()), artist: Some("".into()), album: Some("".into()), album_artist: Some("".into()), year: Some("".into()),
            track: Some((0, 0)), disc: Some((0, 0)), genre: Some("".into()), composer: Some("".into()), comment: Some("".into()), cover: Some(None) };
        write(&p, &none).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), a);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn keeps_others_and_variants() {
        let a = audio();
        let old = tag(&[("TITLE", b"Old", 0), ("REPLAYGAIN_TRACK_GAIN", b"-6.50 dB", 0), ("ALBUMARTIST", b"Old AA", 0), ("Date", b"1999", 0),
            ("TRACKTOTAL", b"9", 0), ("Cover Art (Back)", b"b.jpg\0BACK", 2), ("Track", b"1", 0)], 2000);
        let p = tmp("rg.ape", &[&a[..], &old].concat());
        write(&p, &Edit { title: Some("New".into()), album_artist: Some("AA".into()), year: Some("2024".into()), track: Some((2, 0)), ..Default::default() }).unwrap();
        let k = keys(&p);
        let names: Vec<&str> = k.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["Title", "REPLAYGAIN_TRACK_GAIN", "Album Artist", "Year", "Track", "Cover Art (Back)"]);
        assert_eq!(k[1].1, b"-6.50 dB");
        assert_eq!(k[5].1, b"b.jpg\0BACK");
        assert_eq!(k[4].1, b"2");
        assert_eq!(&std::fs::read(&p).unwrap()[..a.len()], &a[..]);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn id3v1_and_apev1() {
        let a = audio();
        let mut v1 = [0u8; 128];
        v1[..3].copy_from_slice(b"TAG");
        v1[3..6].copy_from_slice(b"Old");
        v1[127] = 17;
        let p = tmp("v1.tta", &[&a[..], &v1].concat());
        write(&p, &Edit { title: Some("Ünïcode 日本".into()), track: Some((7, 9)), genre: Some("hip hop".into()), ..Default::default() }).unwrap();
        let b = std::fs::read(&p).unwrap();
        let t = &b[b.len() - 128..];
        assert_eq!(&t[3..15], b"\xdcn\xefcode ??\0\0");
        assert_eq!((t[125], t[126], t[127]), (0, 7, 7));
        assert_eq!(info(&p).title, "Ünïcode 日本");
        // an APEv1 tag stays when nothing changes, and becomes APEv2 (items kept) when something does
        let old = tag(&[("Title", b"v1 title", 0), ("Artist", b"v1 artist", 0)], 1000);
        let q = tmp("v1.mpc", &[&a[..], &old].concat());
        write(&q, &Edit { comment: Some("".into()), ..Default::default() }).unwrap();
        assert_eq!(std::fs::read(&q).unwrap(), [&a[..], &old].concat());
        write(&q, &Edit { title: Some("v2".into()), ..Default::default() }).unwrap();
        let b = std::fs::read(&q).unwrap();
        assert_eq!(le(&b, b.len() - 24), 2000);
        assert_eq!((info(&q).title.as_str(), info(&q).artist.as_str()), ("v2", "v1 artist"));
        let _ = (std::fs::remove_file(&p), std::fs::remove_file(&q));
    }

    /// Drives the writer on real files for outside checks (mutagen, ffprobe): GROVR_APE_JOB names a UTF-8 file of
    /// lines "path<TAB>field=value<TAB>…" (track/disc as n/t, cover=@image path, cover= removes). No-op without it.
    #[test]
    fn job() {
        let Ok(job) = std::env::var("GROVR_APE_JOB") else { return };
        for line in std::fs::read_to_string(job).unwrap().lines().filter(|l| !l.trim().is_empty()) {
            let mut parts = line.split('\t');
            let path = parts.next().unwrap();
            let mut e = Edit::default();
            let num = |v: &str| { let mut s = v.split('/'); (s.next().unwrap_or("0").parse().unwrap_or(0), s.next().unwrap_or("0").parse().unwrap_or(0)) };
            for kv in parts {
                let (k, v) = kv.split_once('=').unwrap();
                let s = Some(v.to_string());
                match k {
                    "title" => e.title = s, "artist" => e.artist = s, "album" => e.album = s, "album_artist" => e.album_artist = s,
                    "year" => e.year = s, "genre" => e.genre = s, "composer" => e.composer = s, "comment" => e.comment = s,
                    "track" => e.track = Some(num(v)), "disc" => e.disc = Some(num(v)),
                    "cover" => e.cover = Some(v.strip_prefix('@').map(|p| std::fs::read(p).unwrap())),
                    _ => panic!("unknown field {k}"),
                }
            }
            let r = write(Path::new(path), &e);
            println!("JOB {path}: {r:?}");
        }
    }
}
