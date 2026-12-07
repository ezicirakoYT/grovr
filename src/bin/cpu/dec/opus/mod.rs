//! Opus (RFC 6716 with the RFC 8251 fixes): SILK, CELT and hybrid frames of every bandwidth and frame size, mono,
//! stereo and multistream surround (channel mapping family 1, up to 8 channels, put into WAV order), ambisonics
//! (family 2, and family 3 with its demixing matrix, RFC 8486: ACN channel order, as libopus outputs them), always
//! decoded at Opus' own 48 kHz. Containers: Ogg Opus (RFC 7845: pre-skip, granule positions for the exact
//! length and end trimming, the header's output gain, R128 gain tags, bisection seeking) and Matroska / WebM with
//! an Opus track (CodecPrivate = OpusHead, CodecDelay, DiscardPadding, Cues). Seeks decode 1 s of pre-roll
//! (RFC 7845's minimum is 80 ms) before the wanted frame, so the decoder state has converged when output starts.
//!
//! dec.rs is the packet layer, silk.rs and celt.rs the two codecs (ports of libopus' SILK fixed-point and CELT
//! float decoders), rc.rs their range decoder; ogg.rs and mkv.rs the containers.
use super::{tags, Info, Stream};
use std::path::Path;

pub mod rc;
pub mod silk;
pub mod celt;
pub mod dec;
pub mod ogg;
pub mod mkv;

pub const EXTS: &[&str] = &["opus"];

/// Frames handed out per `read` at most.
const CHUNK: usize = 16384;
/// The pre-roll decoded before a seek target. RFC 7845 asks for ≥ 80 ms, but CELT's band energies are predicted
/// from the previous frame's, so a decoder started cold only converges geometrically (about −6 dB per 20 ms):
/// after 80 ms the output can still be off by ~−25 dBFS, after 400 ms it is within ~1e-6 of a full decode. SILK's
/// gain indices are clamped against the previous frame's, which can keep a cold start ~−55 dBFS off for a few
/// hundred ms more; 1 s settles both (and costs a few ms).
const PREROLL: i64 = 48000;

/// OpusHead (RFC 7845 §5.1). Family 3 has no channel mapping: its streams' channels go, in order, through the
/// demixing matrix (`demix`, channels × (streams + coupled), column-major, Q15) to the output channels.
struct Head { channels: usize, pre_skip: i64, gain: i16, streams: usize, coupled: usize, mapping: Vec<u8>, family: u8, demix: Vec<i16> }

/// Whether a channel count is ambisonic (RFC 8486 §3.1): (order + 1)² channels, plus optionally a non-diegetic
/// stereo pair, up to order 14.
fn ambisonic(channels: usize) -> bool {
    (0..=14usize).any(|o| channels == (o + 1) * (o + 1) || channels == (o + 1) * (o + 1) + 2)
}

fn head(b: &[u8]) -> Result<Head, String> {
    if b.len() < 19 || &b[0..8] != b"OpusHead" { return Err("not an Opus stream (no OpusHead)".into()); }
    if b[8] >> 4 != 0 { return Err(format!("unsupported Opus header version {}", b[8])); }
    let channels = b[9] as usize;
    let pre_skip = u16::from_le_bytes([b[10], b[11]]) as i64;
    let gain = i16::from_le_bytes([b[16], b[17]]);
    let family = b[18];
    if channels == 0 { return Err("Opus stream with no channels".into()); }
    let mut demix = Vec::new();
    let (streams, coupled, mapping) = if family == 0 {
        if channels > 2 { return Err("bad Opus header (family 0 with more than 2 channels)".into()); }
        (1, channels - 1, if channels == 2 { vec![0, 1] } else { vec![0] })
    } else if family == 3 {
        if b.len() < 21 || !ambisonic(channels) { return Err("bad Opus header (family 3 with a non-ambisonic channel count)".into()); }
        let (n, m) = (b[19] as usize, b[20] as usize);
        let cols = n + m;
        if n == 0 || m > n || cols > 255 || b.len() < 21 + 2 * channels * cols { return Err("bad Opus header (short demixing matrix)".into()); }
        demix = b[21..21 + 2 * channels * cols].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        (n, m, (0..cols as u8).collect())
    } else {
        if b.len() < 21 + channels { return Err("bad Opus header (short channel mapping)".into()); }
        if family == 1 && channels > 8 { return Err("bad Opus header (family 1 with more than 8 channels)".into()); }
        (b[19] as usize, b[20] as usize, b[21..21 + channels].to_vec())
    };
    Ok(Head { channels, pre_skip, gain, streams, coupled, mapping, family, demix })
}

/// Output channel c takes decoded channel order[c]: Vorbis order (family 1) into WAV order.
fn wav_order(family: u8, ch: usize) -> Vec<usize> {
    if family != 1 { return (0..ch).collect(); }
    match ch {
        3 => vec![0, 2, 1],
        5 => vec![0, 2, 1, 3, 4],
        6 => vec![0, 2, 1, 5, 3, 4],
        7 => vec![0, 2, 1, 6, 5, 3, 4],
        8 => vec![0, 2, 1, 7, 5, 6, 3, 4],
        _ => (0..ch).collect(),
    }
}

fn b64(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut n) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c { b'A'..=b'Z' => c - b'A', b'a'..=b'z' => c - b'a' + 26, b'0'..=b'9' => c - b'0' + 52, b'+' | b'-' => 62, b'/' | b'_' => 63, b'=' => break, _ => continue };
        acc = (acc << 6) | v as u32;
        n += 6;
        if n >= 8 { n -= 8; out.push((acc >> n) as u8); }
    }
    out
}

/// A FLAC picture block (METADATA_BLOCK_PICTURE): (picture type, data).
fn flac_picture(b: &[u8]) -> Option<(u32, Vec<u8>)> {
    let u = |o: usize| -> Option<u32> { Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?)) };
    let ty = u(0)?;
    let ml = u(4)? as usize;
    let dl = u(8usize.checked_add(ml)?)? as usize;
    let at = 12usize.checked_add(ml)?.checked_add(dl)?.checked_add(16)?;
    let n = u(at)? as usize;
    Some((ty, b.get(at + 4..at.checked_add(4)?.checked_add(n)?)?.to_vec()))
}

/// One tag into Info, with the Matroska / Vorbis spellings folded together.
fn set_tag(i: &mut Info, key: &str, v: &str, art: &mut Option<(u32, Vec<u8>)>) {
    let k = key.trim().to_ascii_lowercase();
    match k.as_str() {
        "metadata_block_picture" => {
            if let Some((ty, d)) = flac_picture(&b64(v)) {
                if !d.is_empty() && art.as_ref().map_or(true, |a| a.0 != 3 && ty == 3) { *art = Some((ty, d)); }
            }
        }
        "coverart" => { if art.is_none() { let d = b64(v); if !d.is_empty() { *art = Some((0, d)); } } }
        "r128_track_gain" => { if let Ok(q) = v.trim().parse::<i32>() { i.rg_track_gain = Some(q as f32 / 256.0 + 5.0); } }
        "r128_album_gain" => { if let Ok(q) = v.trim().parse::<i32>() { i.rg_album_gain = Some(q as f32 / 256.0 + 5.0); } }
        "album_artist" | "album artist" | "albumartist" => tags::set(i, "albumartist", v),
        "date_released" | "date_recorded" | "originaldate" | "year" => tags::set(i, "date", v),
        "part_number" | "track" | "tracknumber" => tags::set(i, "tracknumber", v),
        "disc" | "discnumber" | "disc_number" => tags::set(i, "discnumber", v),
        _ => tags::set(i, &k, v),
    }
}

/// The Vorbis comments of an OpusTags packet.
fn opus_tags(b: &[u8], i: &mut Info) {
    if b.len() < 16 || &b[0..8] != b"OpusTags" { return; }
    let u = |o: usize| -> Option<usize> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize) };
    let Some(vl) = u(8) else { return };
    let mut p = 12usize.saturating_add(vl);
    let Some(n) = u(p) else { return };
    p += 4;
    // R128 first so it wins over any REPLAYGAIN_* (which `set` keeps only when nothing came before)
    let mut items = Vec::new();
    for _ in 0..n.min(100_000) {
        let Some(l) = u(p) else { break };
        p += 4;
        let Some(c) = b.get(p..p.saturating_add(l)) else { break };
        p += l;
        let s = String::from_utf8_lossy(c);
        if let Some((k, v)) = s.split_once('=') { items.push((k.to_string(), v.to_string())); }
    }
    items.sort_by_key(|(k, _)| !k.to_ascii_lowercase().starts_with("r128_"));
    let mut art = None;
    for (k, v) in items { set_tag(i, &k, &v, &mut art); }
    if i.art.is_none() { i.art = art.map(|a| a.1); }
}

enum Src { Ogg(ogg::Packets), Mkv(Box<mkv::Mkv>) }

/// Everything open() and probe() need about a file.
struct File0 {
    src: Src,
    head: Head,
    /// The output's length in frames (pre-skip and end trimming applied); None if unknown.
    total: Option<i64>,
    /// Ogg: the granule where the stream starts, and the first page granule.
    base: i64,
    first_granule: i64,
    data_at: u64,
    /// Matroska: the first block's sample position.
    t0: i64,
    tags: Vec<u8>,
}

fn ns_to_samples(ns: i64) -> i64 { ((ns as i128 * 48000 + if ns >= 0 { 500_000_000 } else { -500_000_000 }) / 1_000_000_000) as i64 }

fn duration(data: &[u8], streams: usize) -> usize {
    match dec::parse(data, streams > 1) { Some(p) => p.count * dec::frame_samples(p.toc), None => 0 }
}

fn is_ogg(path: &Path) -> bool {
    use std::io::Read;
    let mut b = [0u8; 4];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut b)).is_ok() && &b == b"OggS"
}

fn load(path: &Path, want_tags: bool) -> Result<File0, String> {
    if is_ogg(path) {
        let mut pages = ogg::Pages::open(path)?;
        let h = ogg::headers(&mut pages)?;
        let hd = head(&h.head)?;
        let last = ogg::last_granule(&mut pages, h.serial, h.data_at);
        let mut pk = ogg::Packets::new(pages, h.serial, h.data_at, false);
        // where the stream starts: the first page with a granule, less the packets that end on it
        let (mut sum, mut base, mut first_g) = (0i64, 0i64, 0i64);
        let mut n = 0;
        while let Some(p) = pk.next() {
            sum += duration(&p, hd.streams) as i64;
            n += 1;
            if pk.drained() && pk.granule != -1 {
                first_g = pk.granule;
                base = if pk.granule < sum { 0 } else { pk.granule - sum };
                break;
            }
            if n > 10_000 { break; }
        }
        pk.restart(h.data_at, false);
        let total = last.map(|g| (g - base - hd.pre_skip).max(0));
        let tags = if want_tags { h.tags } else { Vec::new() };
        return Ok(File0 { src: Src::Ogg(pk), head: hd, total, base, first_granule: first_g, data_at: h.data_at, t0: 0, tags });
    }
    let mut m = mkv::Mkv::open(path, want_tags)?;
    let mut hd = head(&m.meta.head)?;
    if m.meta.codec_delay_ns > 0 { hd.pre_skip = ns_to_samples(m.meta.codec_delay_ns as i64); }
    m.restart(0);
    let t0 = m.next().map(|f| ns_to_samples(f.ns)).unwrap_or(0);
    // the length: from the last block that has our track
    let mut total = None;
    let from = m.meta.cues.last().map(|c| c.1).unwrap_or(m.meta.first_cluster);
    let mut cl = m.clusters(from);
    if cl.is_empty() && from != m.meta.first_cluster { cl = m.clusters(m.meta.first_cluster); }
    for &(at, _) in cl.iter().rev().take(8) {
        m.restart(at);
        let mut last = None;
        while let Some(f) = m.next() { last = Some(f); }
        if let Some(f) = last {
            let n = duration(&f.data, hd.streams) as i64;
            let pos = snap(ns_to_samples(f.ns) - t0);
            total = Some((pos + n - f.discard as i64 - hd.pre_skip).max(0));
            break;
        }
    }
    m.restart(0);
    Ok(File0 { src: Src::Mkv(Box::new(m)), head: hd, total, base: 0, first_granule: 0, data_at: 0, t0, tags: Vec::new() })
}

/// A block's sample position (relative to the first block), snapped to the 2.5 ms grid every Opus packet starts
/// on: Matroska timestamps are usually in whole ms, so 2.5 / 5 ms framing makes them off by up to half a ms.
fn snap(rel: i64) -> i64 {
    let s = (rel as f64 / 120.0).round() as i64 * 120;
    if (s - rel).abs() < 60 { s } else { rel }
}

struct Opus {
    src: Src,
    dec: dec::MsDecoder,
    streams: usize,
    ch: usize,
    order: Vec<usize>,
    pre_skip: i64,
    t0: i64,
    /// The output frame index of the next packet's first sample (None: take it from the next Matroska block).
    cursor: Option<i64>,
    total: i64,
    want: i64,
    /// Packets that end at or before this aren't decoded (they are before the pre-roll).
    skip_before: i64,
    pcm: Vec<f32>,
    out: Vec<f32>,
    out_pos: usize,
    done: bool,
}

impl Opus {
    fn next_packet(&mut self) -> Option<(Vec<u8>, Option<i64>, u64)> {
        match &mut self.src {
            Src::Ogg(p) => p.next().map(|d| (d, None, 0)),
            Src::Mkv(m) => m.next().map(|f| (f.data, Some(f.ns), f.discard)),
        }
    }
}

impl Stream for Opus {
    fn rate(&self) -> u32 { 48000 }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            if self.out_pos < self.out.len() {
                let n = ((self.out.len() - self.out_pos) / self.ch).min(CHUNK) * self.ch;
                out.extend_from_slice(&self.out[self.out_pos..self.out_pos + n]);
                self.out_pos += n;
                return true;
            }
            if self.done { return false; }
            self.out.clear();
            self.out_pos = 0;
            if self.cursor.is_some_and(|c| c >= self.total) { self.done = true; return false; }
            let Some((data, ns, discard)) = self.next_packet() else { self.done = true; return false };
            let n = duration(&data, self.streams) as i64;
            if n == 0 { continue; }
            let start = match self.cursor { Some(c) => c, None => snap(ns_to_samples(ns.unwrap_or(0)) - self.t0) - self.pre_skip };
            let end = start + n;
            self.cursor = Some(end);
            if end <= self.skip_before { continue; }
            self.pcm.clear();
            let got = self.dec.decode(&data, &mut self.pcm) as i64;
            if got != n { self.pcm.resize(n as usize * self.ch, 0.0); }
            let lo = start.max(self.want).max(0);
            let hi = end.min(self.total).min(end - discard as i64);
            if lo >= hi { continue; }
            let ch = self.ch;
            for t in lo..hi {
                let f = &self.pcm[(t - start) as usize * ch..(t - start + 1) as usize * ch];
                for &k in &self.order { self.out.push(f[k]); }
            }
        }
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let f = load(path, false)?;
    let h = &f.head;
    let total = f.total.unwrap_or(i64::MAX);
    let want = if at.is_finite() && at > 0.0 { ((at * 48000.0).round() as i64).min(if f.total.is_some() { total } else { i64::MAX }) } else { 0 };
    let dec = if h.family == 3 {
        dec::MsDecoder::new(h.mapping.len(), h.streams, h.coupled, &h.mapping, h.gain)?.demixed(h.channels, &h.demix)
    } else {
        dec::MsDecoder::new(h.channels, h.streams, h.coupled, &h.mapping, h.gain)?
    };
    let mut s = Opus {
        src: f.src, dec, streams: h.streams, ch: h.channels, order: wav_order(h.family, h.channels), pre_skip: h.pre_skip, t0: f.t0,
        cursor: None, total, want, skip_before: want - PREROLL, pcm: Vec::new(), out: Vec::new(), out_pos: 0, done: false,
    };
    let start = want - PREROLL; // decoding must start at or before this
    match &mut s.src {
        Src::Ogg(pk) => {
            // the granule the pre-roll starts at; from the stream's start when that is before the first page's end
            let g = start + f.base + h.pre_skip;
            match if g > f.first_granule { ogg::seek_page(&mut pk.pages, pk.serial, f.data_at, g) } else { None } {
                Some((off, pg)) => { pk.restart(off, true); s.cursor = Some(pg - f.base - h.pre_skip); }
                None => { pk.restart(f.data_at, false); s.cursor = Some(-h.pre_skip); }
            }
        }
        Src::Mkv(m) => {
            // the last cue / cluster at least 1 ms before the pre-roll's start
            let target_ns = ((start + h.pre_skip + f.t0) as i128 * 1_000_000_000 / 48000) as i64 - 1_000_000;
            let scale = m.meta.scale as i64;
            let mut at = 0u64;
            if start > 0 {
                if !m.meta.cues.is_empty() {
                    for &(t, pos) in &m.meta.cues { if (t as i64).saturating_mul(scale) <= target_ns { at = pos; } }
                } else {
                    let first = m.meta.first_cluster;
                    for (pos, t) in m.clusters(first) { if t.saturating_mul(scale) <= target_ns { at = pos; } else { break; } }
                }
            }
            m.restart(at);
            s.cursor = None;
        }
    }
    Ok((Box::new(s), want.max(0) as u64))
}

pub fn probe(path: &Path) -> Option<Info> {
    let f = load(path, true).ok()?;
    let mut i = Info { secs: f.total.unwrap_or(0) as f64 / 48000.0, ..Default::default() };
    match &f.src {
        Src::Ogg(_) => opus_tags(&f.tags, &mut i),
        Src::Mkv(m) => {
            let mut items = m.meta.tags.clone();
            items.sort_by_key(|(k, _)| !k.to_ascii_lowercase().starts_with("r128_"));
            let mut art = None;
            for (k, v) in &items { set_tag(&mut i, k, v, &mut art); }
            tags::set(&mut i, "title", &m.meta.title);
            i.art = m.meta.art.clone().or(art.map(|a| a.1));
        }
    }
    Some(i)
}

/// Whether an Ogg file's first logical stream is Opus.
#[allow(dead_code)] // the format router calls it
pub fn sniff_ogg(path: &Path) -> bool {
    let Ok(mut pages) = ogg::Pages::open(path) else { return false };
    match pages.page_at(0) { Some(p) => p.flags & 2 != 0 && p.body.len() >= 19 && &p.body[0..8] == b"OpusHead", None => false }
}

/// Whether a Matroska / WebM file's first audio track is Opus.
#[allow(dead_code)] // the format router calls it
pub fn sniff_mkv(path: &Path) -> bool { mkv::sniff(path) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_and_picture() {
        assert_eq!(b64("TWFu"), b"Man");
        assert_eq!(b64("TWE="), b"Ma");
        let mut blk = Vec::new();
        blk.extend_from_slice(&3u32.to_be_bytes());
        blk.extend_from_slice(&10u32.to_be_bytes());
        blk.extend_from_slice(b"image/jpeg");
        blk.extend_from_slice(&0u32.to_be_bytes());
        blk.extend_from_slice(&[0u8; 16]);
        blk.extend_from_slice(&3u32.to_be_bytes());
        blk.extend_from_slice(&[1, 2, 3]);
        assert_eq!(flac_picture(&blk), Some((3, vec![1, 2, 3])));
        assert_eq!(flac_picture(&blk[..blk.len() - 1]), None);
    }

    /// OpusHead of mapping family 3: an ambisonic channel count and a full demixing matrix are required.
    #[test]
    fn family3_head() {
        let mk = |ch: u8, n: u8, m: u8, matrix: usize| {
            let mut b = b"OpusHead".to_vec();
            b.extend_from_slice(&[1, ch, 0x38, 1, 0x80, 0xbb, 0, 0, 0, 0, 3, n, m]);
            b.extend((0..matrix).flat_map(|i| (i as i16 * 7 - 30).to_le_bytes()));
            b
        };
        let h = head(&mk(4, 2, 2, 16)).unwrap();
        assert_eq!((h.channels, h.streams, h.coupled, h.family), (4, 2, 2, 3));
        assert_eq!(h.mapping, vec![0, 1, 2, 3]);
        assert_eq!(h.demix.len(), 16);
        assert_eq!((h.demix[0], h.demix[15]), (-30, 75));
        // 9 + 2 non-diegetic channels from 10 streams, one coupled: an 11 × 11 matrix
        assert!(head(&mk(11, 10, 1, 121)).is_ok());
        assert!(head(&mk(4, 2, 2, 15)).is_err());
        assert!(head(&mk(5, 3, 2, 25)).is_err());
        assert!(head(&mk(4, 0, 0, 0)).is_err());
        assert!(ambisonic(1) && ambisonic(6) && ambisonic(225) && ambisonic(227) && !ambisonic(10) && !ambisonic(256));
    }

    /// OPUS_BENCH=<file>;<file>… decodes each file in process and prints the speed (run with --nocapture)
    #[test]
    fn bench_env() {
        let Ok(v) = std::env::var("OPUS_BENCH") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let t = std::time::Instant::now();
            let (mut s, _) = open(Path::new(p), 0.0).unwrap();
            let mut out = Vec::new();
            let mut n = 0usize;
            while { out.clear(); s.read(&mut out) } { n += out.len(); }
            let secs = n as f64 / s.channels() as f64 / 48000.0;
            let el = t.elapsed().as_secs_f64();
            println!("{p}: {secs:.1} s of {} ch in {:.0} ms = {:.0}x realtime", s.channels(), el * 1000.0, secs / el);
            let t = std::time::Instant::now();
            let (mut s, _) = open(Path::new(p), secs * 0.6).unwrap();
            out.clear();
            s.read(&mut out);
            println!("  seek to 60 % + first read: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        }
    }

    /// OPUS_PROBE=<file>;<file>… prints what probe finds (run with --nocapture)
    #[test]
    fn probe_env() {
        let Ok(v) = std::env::var("OPUS_PROBE") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let i = probe(Path::new(p));
            println!("{p}: {:?}", i.map(|i| (i.secs, i.secs * 48000.0, i.title, i.artist, i.album, i.album_artist, i.year, i.track, i.disc, i.art.map(|a| a.len()), i.rg_track_gain, i.rg_album_gain)));
            println!("  sniff_ogg {} sniff_mkv {}", sniff_ogg(Path::new(p)), sniff_mkv(Path::new(p)));
        }
    }
}
