//! Sony ATRAC: ATRAC1 (MiniDisc .aea), ATRAC3 (LP2/LP4, joint stereo), ATRAC3plus (mono … 7.1) and ATRAC9
//! (PS Vita / PS4), in their containers: MD Studio .aea (2048-byte header, then 212-byte sound units per channel),
//! Sony OpenMG .oma/.aa3/.omg (an ID3v2 tag with the magic "ea3", a 96-byte EA3 header, then fixed-size frames;
//! DRM-encrypted ones are refused) and RIFF WAVE .at3/.at9/.wav (format 0x0270 = ATRAC3, WAVE_FORMAT_EXTENSIBLE
//! with Sony's GUIDs = ATRAC3plus / ATRAC9).
//!
//! Length and delay: an .at3/.at9 'fact' chunk gives the playable length and the encoder delay; the decoder's own
//! delay is added the way Sony's tools do (ATRAC3 +69 samples, ATRAC3plus +184 / +368 by the fact layout; ATRAC9
//! none), and the output is trimmed to exactly that span (loop points in 'smpl' are ignored: the file plays once).
//! .aea and .oma carry no delay, so they play every decoded sample. Seeking decodes from a few frames earlier
//! (every state the codecs keep is rebuilt within that preroll), so a seek lands on exactly the sample a full
//! decode would give there.
//!
//! The decoders follow FFmpeg's (libavcodec atrac1/atrac3/atrac3plus/atrac9) behaviour as of 2026, including two
//! fixes newer than FFmpeg 8.0: ATRAC3 counts the last coded subband's band, and ATRAC9's allocation curve has
//! 16 (not 6) as its 25th value.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

mod dsp;
mod at1;
mod at3;
mod at3p;
mod at3p_tab;
mod at9;
mod at9_tab;

pub const EXTS: &[&str] = &["aea", "oma", "aa3", "omg", "at3", "at9"];

/// Frames handed out per `read`.
const CHUNK: usize = 16384;

/// One codec's decoder: a packet (sound unit group / frame / superframe) into planar channels in WAV order.
trait Codec: Send {
    /// false: the packet didn't decode (the caller plays silence for it)
    fn decode(&mut self, pkt: &[u8], out: &mut [Vec<f32>]) -> bool;
    /// The index of the packet the next `decode` gets (after a seek).
    fn seek(&mut self, _packet: u64) {}
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind { At1, At3 { joint: bool }, At3p, At9 { cfg: [u8; 4] } }

enum Tags { None, Title(String), Id3(Vec<u8>), Riff { info: Vec<([u8; 4], String)>, id3: Vec<u64> } }

struct Src {
    kind: Kind,
    ch: usize,
    rate: u32,
    /// bytes per packet
    block: usize,
    /// samples per channel per packet
    spf: usize,
    data_at: u64,
    packets: u64,
    /// samples dropped at the start (delay), and the playable length after them
    skip: u64,
    len: u64,
    tags: Tags,
}

const GUID_AT3P: [u8; 16] = [0xBF, 0xAA, 0x23, 0xE9, 0x58, 0xCB, 0x71, 0x44, 0xA1, 0x19, 0xFF, 0xFA, 0x01, 0xE4, 0xCE, 0x62];
const GUID_AT9: [u8; 16] = [0xD2, 0x42, 0xE1, 0x47, 0xBA, 0x36, 0x8D, 0x4D, 0x88, 0xFC, 0x61, 0x65, 0x4F, 0x8C, 0x83, 0x6C];

fn u16le(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn u32le(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

/// Tag text: up to the first NUL, UTF-8 when it is, Latin-1 otherwise.
fn text(b: &[u8]) -> String {
    let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
    match std::str::from_utf8(b) { Ok(s) => s.trim().to_string(), Err(_) => b.iter().map(|&c| c as char).collect::<String>().trim().to_string() }
}

fn read_at(f: &mut File, at: u64, n: usize) -> Option<Vec<u8>> {
    let mut b = vec![0u8; n];
    f.seek(SeekFrom::Start(at)).ok()?;
    f.read_exact(&mut b).ok()?;
    Some(b)
}

/// Samples per channel per packet and the packet count for a codec over `bytes` of data.
fn layout(kind: Kind, ch: usize, block: usize, bytes: u64) -> Result<(usize, u64), String> {
    if block == 0 || block > 1 << 16 { return Err("bad ATRAC block size".into()); }
    let spf = match kind {
        Kind::At1 => 512,
        Kind::At3 { .. } => 1024,
        Kind::At3p => 2048,
        Kind::At9 { cfg } => at9::Config::parse(&cfg)?.spf(),
    };
    if ch == 0 || ch > 8 { return Err(format!("unsupported ATRAC channel count {ch}")); }
    // a cut-off last ATRAC3plus frame still plays (zero-padded), as the reference decoder does; the others need whole ones
    let part = (kind == Kind::At3p && bytes % block as u64 != 0) as u64;
    Ok((spf, bytes / block as u64 + part))
}

fn parse_aea(f: &mut File, flen: u64) -> Result<Src, String> {
    let h = read_at(f, 0, 2048).ok_or("truncated AEA header")?;
    if u32le(&h, 0) != 0x800 { return Err("not an AEA file".into()); }
    let ch = h[264] as usize;
    if !(1..=8).contains(&ch) { return Err(format!("unsupported AEA channel count {ch}")); }
    let block = at1::SU * ch;
    let (spf, packets) = layout(Kind::At1, ch, block, flen.saturating_sub(2048))?;
    Ok(Src { kind: Kind::At1, ch, rate: 44100, block, spf, data_at: 2048, packets, skip: 0, len: packets * spf as u64, tags: Tags::Title(text(&h[4..260])) })
}

fn parse_oma(f: &mut File, flen: u64) -> Result<Src, String> {
    let mut at = 0u64;
    let mut tag = Vec::new();
    let h = read_at(f, 0, 10).ok_or("not an OMA file")?;
    if (&h[0..3] == b"ea3" || &h[0..3] == b"ID3") && h[6..10].iter().all(|&b| b & 0x80 == 0) {
        let size = h[6..10].iter().fold(0u64, |s, &b| (s << 7) | b as u64);
        at = 10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 };
        if at <= 1 << 24 { tag = read_at(f, 0, at as usize).unwrap_or_default(); }
    }
    let e = read_at(f, at, 96).ok_or("truncated OMA file")?;
    if &e[0..3] != b"EA3" || e[4] != 0 || e[5] != 96 { return Err("not an OMA file (no EA3 header)".into()); }
    let eid = u16::from_be_bytes([e[6], e[7]]);
    if eid != 0xFFFF && eid != 0xFF80 { return Err("protected (OpenMG-encrypted ATRAC)".into()); }
    let params = u32::from_be_bytes([0, e[33], e[34], e[35]]);
    const SRATE: [u32; 8] = [32000, 44100, 48000, 88200, 96000, 0, 0, 0];
    let rate = SRATE[((params >> 13) & 7) as usize];
    let (kind, ch, block) = match e[32] {
        0 => (Kind::At3 { joint: (params >> 17) & 1 != 0 }, 2, (params & 0x3FF) as usize * 8),
        1 => {
            let id = (params >> 10) & 7;
            if id == 0 { return Err("bad ATRAC3plus channel id".into()); }
            (Kind::At3p, [1, 2, 3, 4, 6, 7, 8][id as usize - 1], (params & 0x3FF) as usize * 8 + 8)
        }
        33 | 34 => return Err("ATRAC Advanced Lossless is not supported".into()),
        c => return Err(format!("OMA codec {c} is not ATRAC")),
    };
    if rate == 0 { return Err("unsupported OMA sample rate".into()); }
    let data_at = at + 96;
    let (spf, packets) = layout(kind, ch, block, flen.saturating_sub(data_at))?;
    Ok(Src { kind, ch, rate, block, spf, data_at, packets, skip: 0, len: packets * spf as u64, tags: if tag.is_empty() { Tags::None } else { Tags::Id3(tag) } })
}

/// A RIFF WAVE: 'fmt ' (codec, channels, block size, codec parameters), 'fact' (length, delay), 'data', and
/// for tags LIST/INFO and 'id3 ' chunks.
fn parse_riff(f: &mut File, flen: u64, want_tags: bool) -> Result<Src, String> {
    let h = read_at(f, 0, 12).ok_or("not a RIFF file")?;
    if &h[0..4] != b"RIFF" || &h[8..12] != b"WAVE" { return Err("not a RIFF WAVE file".into()); }
    let (mut fmt, mut fact, mut data) = (None::<Vec<u8>>, None::<Vec<u8>>, None::<(u64, u64)>);
    let (mut info, mut id3) = (Vec::new(), Vec::new());
    let mut p = 12u64;
    while p + 8 <= flen {
        let Some(c) = read_at(f, p, 8) else { break };
        let size = u32le(&c, 4) as u64;
        let body = p + 8;
        match &c[0..4] {
            b"fmt " if size >= 16 && size < 4096 => fmt = read_at(f, body, size as usize),
            b"fact" if size >= 4 && size <= 64 => fact = read_at(f, body, size as usize),
            b"data" => { data = Some((body, size.min(flen - body))); }
            b"LIST" if want_tags && size >= 4 && size <= 1 << 20 => {
                if let Some(l) = read_at(f, body, size as usize) {
                    if &l[0..4] == b"INFO" {
                        let mut q = 4usize;
                        while q + 8 <= l.len() {
                            let n = u32le(&l, q + 4) as usize;
                            let Some(e) = (q + 8).checked_add(n).filter(|&e| e <= l.len()) else { break };
                            info.push((l[q..q + 4].try_into().unwrap(), text(&l[q + 8..e])));
                            q = e + (n & 1);
                        }
                    }
                }
            }
            b"id3 " | b"ID3 " => id3.push(body),
            _ => {}
        }
        if data.is_some() && !want_tags { break; }
        p = body + size + (size & 1);
    }
    let fmt = fmt.ok_or("RIFF file without a format chunk")?;
    let (data_at, data_len) = data.ok_or("RIFF file without a data chunk")?;
    let (tag, ch, rate, block) = (u16le(&fmt, 0), u16le(&fmt, 2) as usize, u32le(&fmt, 4), u16le(&fmt, 12) as usize);
    let ext = if fmt.len() >= 18 { &fmt[18..fmt.len().min(18 + u16le(&fmt, 16) as usize)] } else { &[][..] };
    let kind = match tag {
        0x0270 => {
            if ext.len() < 14 { return Err("ATRAC3 format without its parameters".into()); }
            let ff = (u16le(ext, 10) as usize).max(1);
            if ![96, 152, 192].iter().any(|&b| block == b * ch * ff) { return Err(format!("unsupported ATRAC3 frame size {block}")); }
            Kind::At3 { joint: u16le(ext, 6) != 0 }
        }
        0xFFFE if ext.len() >= 22 && ext[6..22] == GUID_AT3P => Kind::At3p,
        0xFFFE if ext.len() >= 34 && ext[6..22] == GUID_AT9 => {
            if u32le(ext, 22) > 2 { return Err("unsupported ATRAC9 version".into()); }
            Kind::At9 { cfg: ext[26..30].try_into().unwrap() }
        }
        _ => return Err("not an ATRAC RIFF file".into()),
    };
    let (spf, packets) = layout(kind, ch, block, data_len)?;
    let mut rate = rate;
    if let Kind::At9 { cfg } = kind {
        let c = at9::Config::parse(&cfg)?;
        if c.channels() != ch { return Err("ATRAC9 channel count mismatch".into()); }
        rate = c.rate();
    }
    let total = packets * spf as u64;
    // the fact chunk: length and encoder delay (see the module notes)
    let (mut skip, mut len) = match kind {
        Kind::At3 { .. } => (1024 + 69, 0),
        Kind::At3p => (2048 + 184, 0),
        _ => (0, 0),
    };
    if let Some(fc) = &fact {
        let n = u32le(fc, 0) as u64;
        skip = match (kind, fc.len()) {
            (Kind::At3 { .. }, 8) => u32le(fc, 4) as u64 + 69,
            (Kind::At3 { .. }, 12) => u32le(fc, 8) as u64 + 69,
            (Kind::At3 { .. }, _) => 1024 + 69,
            (Kind::At3p, 8) => u32le(fc, 4) as u64 + 368,
            (Kind::At3p, 12) => u32le(fc, 8) as u64 + 184,
            (Kind::At3p, _) => 2048 + 184,
            (Kind::At9 { .. }, 12) => u32le(fc, 8) as u64,
            _ => 0,
        };
        len = n;
    }
    let skip = skip.min(total);
    if len == 0 || len > total - skip { len = total - skip; }
    Ok(Src { kind, ch, rate, block, spf, data_at, packets, skip, len, tags: Tags::Riff { info, id3 } })
}

fn parse(path: &Path, want_tags: bool) -> Result<(Src, File), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let mut m = [0u8; 4];
    f.read_exact(&mut m).map_err(|_| "not an ATRAC file")?;
    let s = if &m == b"RIFF" {
        parse_riff(&mut f, flen, want_tags)?
    } else if u32::from_le_bytes(m) == 0x800 {
        parse_aea(&mut f, flen)?
    } else {
        parse_oma(&mut f, flen)?
    };
    if s.rate == 0 { return Err("bad sample rate".into()); }
    Ok((s, f))
}

/// Whether a file is a RIFF WAVE carrying ATRAC3, ATRAC3plus or ATRAC9.
#[allow(dead_code)] // for dec::find to route such .wav files here
pub fn sniff_wav(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    let Ok(flen) = f.metadata().map(|m| m.len()) else { return false };
    let mut m = [0u8; 4];
    f.read_exact(&mut m).is_ok() && &m == b"RIFF" && parse_riff(&mut f, flen, false).is_ok()
}

fn codec(s: &Src) -> Result<Box<dyn Codec>, String> {
    Ok(match s.kind {
        Kind::At1 => Box::new(at1::At1::new(s.ch)),
        Kind::At3 { joint } => {
            if joint && s.ch % 2 != 0 { return Err("ATRAC3 joint stereo needs an even channel count".into()); }
            Box::new(at3::At3::new(s.ch, s.block, joint))
        }
        Kind::At3p => Box::new(at3p::At3p::new(s.ch)?),
        Kind::At9 { cfg } => Box::new(at9::At9::new(&at9::Config::parse(&cfg)?, s.block)),
    })
}

/// Packets decoded and thrown away before a seek target, so every carried state (overlap, QMF / PQF history,
/// gain and matrixing lag, scale factor prediction) is what a decode from the start would have there.
fn preroll(k: Kind) -> u64 { match k { Kind::At1 => 2, Kind::At3 { .. } => 4, Kind::At3p => 3, Kind::At9 { .. } => 4 } }

struct Atrac {
    f: BufReader<File>, codec: Box<dyn Codec>, ch: usize, rate: u32, block: usize, spf: usize,
    next: u64, packets: u64, pcm: Vec<Vec<f32>>, have: usize, pos: usize, drop: u64, left: u64, buf: Vec<u8>,
}

impl Atrac {
    /// Decodes the next packet into `pcm`; false at the end of the data (or of a truncated file).
    fn packet(&mut self) -> bool {
        if self.next >= self.packets { return false; }
        self.buf.resize(self.block, 0);
        let mut got = 0;
        while got < self.block {
            match self.f.read(&mut self.buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        // only the last packet may be short (see `layout`)
        if got == 0 || (got < self.block && self.next + 1 < self.packets) { return false; }
        self.next += 1;
        // a short last packet goes in as it is (ATRAC3plus decodes what there is; the others refuse it)
        if !self.codec.decode(&self.buf[..got], &mut self.pcm) { for c in &mut self.pcm { c.fill(0.0); } }
        self.have = self.spf;
        self.pos = 0;
        true
    }
}

impl Stream for Atrac {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            if self.left == 0 { return false; }
            if self.pos >= self.have && !self.packet() { return false; }
            let d = (self.drop.min((self.have - self.pos) as u64)) as usize;
            self.pos += d;
            self.drop -= d as u64;
            if self.pos < self.have { break; }
        }
        let n = (self.have - self.pos).min(CHUNK).min(self.left as usize);
        out.reserve(n * self.ch);
        for i in self.pos..self.pos + n { for c in &self.pcm { out.push(c[i]); } }
        self.pos += n;
        self.left -= n as u64;
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (s, f) = parse(path, false)?;
    let want = if at.is_finite() && at > 0.0 { ((at * s.rate as f64).round() as u64).min(s.len) } else { 0 };
    let abs = s.skip + want;
    let pkt = abs / s.spf as u64;
    let first = pkt.saturating_sub(preroll(s.kind)).min(s.packets);
    let mut f = BufReader::with_capacity(64 << 10, f);
    f.seek(SeekFrom::Start(s.data_at + first * s.block as u64)).map_err(|e| e.to_string())?;
    let mut codec = codec(&s)?;
    codec.seek(first);
    let st = Atrac {
        f, codec, ch: s.ch, rate: s.rate, block: s.block, spf: s.spf, next: first, packets: s.packets,
        pcm: vec![vec![0.0; s.spf]; s.ch], have: 0, pos: 0, drop: abs - first * s.spf as u64, left: s.len - want, buf: Vec::new(),
    };
    Ok((Box::new(st), want))
}

/// An ID3v2 tag held in memory (OMA's "ea3" one reads as plain ID3v2), into `i`.
fn id3_bytes(mut b: Vec<u8>, i: &mut Info) {
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::{MetadataBuilder, StandardTagKey};
    if b.len() < 10 { return; }
    b[0..3].copy_from_slice(b"ID3");
    let mut mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(b)), Default::default());
    let mut mb = MetadataBuilder::new();
    if symphonia_metadata::id3v2::read_id3v2(&mut mss, &mut mb).is_err() { return; }
    let md = mb.metadata();
    for t in md.tags() {
        let key = match t.std_key {
            Some(StandardTagKey::TrackTitle) => "title",
            Some(StandardTagKey::Artist) => "artist",
            Some(StandardTagKey::Album) => "album",
            Some(StandardTagKey::AlbumArtist) => "albumartist",
            Some(StandardTagKey::Date | StandardTagKey::OriginalDate) => "date",
            Some(StandardTagKey::TrackNumber) => "tracknumber",
            Some(StandardTagKey::DiscNumber) => "discnumber",
            Some(StandardTagKey::ReplayGainTrackGain) => "replaygain_track_gain",
            Some(StandardTagKey::ReplayGainTrackPeak) => "replaygain_track_peak",
            Some(StandardTagKey::ReplayGainAlbumGain) => "replaygain_album_gain",
            Some(StandardTagKey::ReplayGainAlbumPeak) => "replaygain_album_peak",
            _ => continue,
        };
        tags::set(i, key, &t.value.to_string());
    }
    if i.art.is_none() { i.art = md.visuals().first().map(|v| v.data.to_vec()); }
}

pub fn probe(path: &Path) -> Option<Info> {
    let (s, f) = parse(path, true).ok()?;
    drop(f);
    let mut i = Info { secs: s.len as f64 / s.rate as f64, ..Default::default() };
    match s.tags {
        Tags::None => {}
        Tags::Title(t) => tags::set(&mut i, "title", &t),
        Tags::Id3(b) => id3_bytes(b, &mut i),
        Tags::Riff { info, id3 } => {
            for off in id3 { tags::id3v2_at(path, off, &mut i); }
            for (id, v) in &info {
                let key = match id {
                    b"INAM" => "title",
                    b"IART" => "artist",
                    b"IPRD" => "album",
                    b"ICRD" => "date",
                    b"ITRK" | b"IPRT" => "tracknumber",
                    _ => continue,
                };
                tags::set(&mut i, key, v);
            }
        }
    }
    Some(i)
}

#[cfg(test)]
mod tests;
