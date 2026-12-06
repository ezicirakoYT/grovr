//! Tag readers the formats share: APEv2 (WavPack, Monkey's Audio, TTA, TAK, OptimFROG, Musepack), ID3v1, and ID3v2
//! (a tag inside a file's own chunk, as AIFF and DSDIFF carry it).
#![allow(dead_code)] // each helper is used by some formats
use super::Info;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

fn num(s: &str) -> u32 { s.trim().chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0) }
/// "-6.50 dB" → -6.5
fn db(s: &str) -> Option<f32> { s.trim().trim_end_matches(|c: char| c.is_ascii_alphabetic() || c.is_whitespace()).trim().parse().ok() }

/// One tag value into Info, by its (case-insensitive) key; the first value of a key wins.
/// ID3 frames that symphonia files as a date but that hold no year: TDAT (day and month, "2801"), TIME (hour and
/// minute), TRDA (free text), and ID3v2.2's TDA / TIM / TRD.
pub fn not_a_year(frame: &str) -> bool {
    let k = frame.to_ascii_uppercase();
    k.starts_with("TDA") || k.starts_with("TIM") || k.starts_with("TRD")
}

pub fn set(i: &mut Info, key: &str, v: &str) {
    let v = v.trim();
    if v.is_empty() { return; }
    let first = |s: &mut String| if s.is_empty() { *s = v.to_string() };
    match key.to_ascii_lowercase().as_str() {
        "title" => first(&mut i.title),
        "artist" => first(&mut i.artist),
        "album" => first(&mut i.album),
        "album artist" | "albumartist" => first(&mut i.album_artist),
        // a year only when it looks like one (ID3's day-month TDAT and TIME are kept out by not_a_year); a tagged
        // future year ("2138") stays as tagged
        "year" | "date" | "originaldate" => if i.year.is_empty() { let y: String = v.chars().take(4).collect(); if y.len() == 4 && y.parse::<u32>().map_or(false, |n| n >= 1000) { i.year = y } },
        "genre" | "tcon" | "\u{a9}gen" => first(&mut i.genre),
        "track" | "tracknumber" => if i.track == 0 { i.track = num(v) },
        "disc" | "discnumber" => if i.disc == 0 { i.disc = num(v) },
        "replaygain_track_gain" => i.rg_track_gain = i.rg_track_gain.or(db(v)),
        "replaygain_track_peak" => i.rg_track_peak = i.rg_track_peak.or(v.parse().ok()),
        "replaygain_album_gain" => i.rg_album_gain = i.rg_album_gain.or(db(v)),
        "replaygain_album_peak" => i.rg_album_peak = i.rg_album_peak.or(v.parse().ok()),
        _ => {}
    }
}

/// The APEv2 tag at the end of a file (before an ID3v1 tag, if there is one), into `i`. True when there was one.
pub fn apev2(path: &Path, i: &mut Info) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let Ok(len) = f.seek(SeekFrom::End(0)) else { return false };
    let mut foot = [0u8; 32];
    // the footer: right at the end, or 128 bytes earlier when an ID3v1 tag follows
    let mut at = None;
    for back in [32u64, 160] {
        if len < back { continue; }
        if f.seek(SeekFrom::Start(len - back)).is_err() || f.read_exact(&mut foot).is_err() { continue; }
        if &foot[0..8] == b"APETAGEX" { at = Some(len - back); break; }
    }
    let Some(foot_at) = at else { return false };
    let size = u32::from_le_bytes(foot[12..16].try_into().unwrap()) as u64; // items + footer
    let count = u32::from_le_bytes(foot[16..20].try_into().unwrap());
    if size < 32 || size > foot_at + 32 || size > 64 << 20 { return false; }
    let start = foot_at + 32 - size;
    let mut b = vec![0u8; (size - 32) as usize];
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut b).is_err() { return false; }
    let mut p = 0usize;
    for _ in 0..count {
        if p + 8 > b.len() { break; }
        let vlen = u32::from_le_bytes(b[p..p + 4].try_into().unwrap()) as usize;
        let flags = u32::from_le_bytes(b[p + 4..p + 8].try_into().unwrap());
        let k0 = p + 8;
        let Some(kz) = b[k0..].iter().position(|&c| c == 0) else { break };
        let key = String::from_utf8_lossy(&b[k0..k0 + kz]).into_owned();
        let v0 = k0 + kz + 1;
        if v0 + vlen > b.len() { break; }
        let val = &b[v0..v0 + vlen];
        match (flags >> 1) & 3 {
            0 => { let s = String::from_utf8_lossy(val); set(i, &key, s.split('\0').next().unwrap_or("")); }
            // binary: a cover is "file name\0" then the picture
            1 if key.to_ascii_lowercase().starts_with("cover art") && i.art.is_none() => {
                if let Some(z) = val.iter().position(|&c| c == 0) { i.art = Some(val[z + 1..].to_vec()); }
            }
            _ => {}
        }
        p = v0 + vlen;
    }
    true
}

/// The ID3v1 tag in a file's last 128 bytes, into `i` (only the fields still empty). True when there was one.
pub fn id3v1(path: &Path, i: &mut Info) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut t = [0u8; 128];
    if f.seek(SeekFrom::End(-128)).is_err() || f.read_exact(&mut t).is_err() || &t[0..3] != b"TAG" { return false; }
    let s = |r: std::ops::Range<usize>| t[r].iter().take_while(|&&c| c != 0).map(|&c| c as char).collect::<String>();
    set(i, "title", &s(3..33));
    set(i, "artist", &s(33..63));
    set(i, "album", &s(63..93));
    set(i, "year", &s(93..97));
    if t[125] == 0 && t[126] != 0 && i.track == 0 { i.track = t[126] as u32; }
    true
}

/// An ID3v2 tag that starts at `offset` in a file (AIFF's "ID3 " chunk, DSDIFF's, a WAV's "id3 "), into `i`.
pub fn id3v2_at(path: &Path, offset: u64, i: &mut Info) -> bool {
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::{MetadataBuilder, StandardTagKey};
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    if f.seek(SeekFrom::Start(offset)).is_err() { return false; }
    let mut mss = MediaSourceStream::new(Box::new(f), Default::default());
    let mut b = MetadataBuilder::new();
    if symphonia_metadata::id3v2::read_id3v2(&mut mss, &mut b).is_err() { return false; }
    let md = b.metadata();
    // the release date before an original-release date (TORY/TDOR), whichever comes first in the tag: the year is
    // the real date's when there is one
    let mut tags: Vec<_> = md.tags().iter().collect();
    tags.sort_by_key(|t| t.std_key == Some(StandardTagKey::OriginalDate));
    for t in tags {
        if t.std_key == Some(StandardTagKey::Date) && not_a_year(&t.key) { continue; }
        let v = t.value.to_string();
        let key = match t.std_key {
            Some(StandardTagKey::TrackTitle) => "title",
            Some(StandardTagKey::Artist) => "artist",
            Some(StandardTagKey::Album) => "album",
            Some(StandardTagKey::AlbumArtist) => "albumartist",
            Some(StandardTagKey::Date | StandardTagKey::OriginalDate) => "date",
            Some(StandardTagKey::TrackNumber) => "tracknumber",
            Some(StandardTagKey::Genre) => "genre",
            Some(StandardTagKey::DiscNumber) => "discnumber",
            Some(StandardTagKey::ReplayGainTrackGain) => "replaygain_track_gain",
            Some(StandardTagKey::ReplayGainTrackPeak) => "replaygain_track_peak",
            Some(StandardTagKey::ReplayGainAlbumGain) => "replaygain_album_gain",
            Some(StandardTagKey::ReplayGainAlbumPeak) => "replaygain_album_peak",
            _ => continue,
        };
        set(i, key, &v);
    }
    if i.art.is_none() { i.art = md.visuals().first().map(|v| v.data.to_vec()); }
    true
}
