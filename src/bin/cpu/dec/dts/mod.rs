//! DTS: Coherent Acoustics core streams (.dts / .cpt: 16-bit or 14-bit words, either byte order; with the XCH,
//! XXCH, X96 and XBR extensions) and DTS-HD Master Audio (.dtshd with its DTSHDHDR chunks, or raw), whose XLL
//! extension decodes bit-exactly to the original PCM. Written from ETSI TS 102 114 and FFmpeg's reference decoder.
//! Lossy streams come out as floats (bits 0); Master Audio as its integer PCM (bits 16 or 24).
mod bits;
mod core;
mod tables;
mod xll;

use super::{Info, Stream};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["dts", "dtshd", "dtsma", "cpt"];

// speakers (bit positions of the DTS speaker mask)
pub(crate) const SP_C: usize = 0;
pub(crate) const SP_L: usize = 1;
pub(crate) const SP_R: usize = 2;
pub(crate) const SP_LS: usize = 3;
pub(crate) const SP_RS: usize = 4;
pub(crate) const SP_LFE1: usize = 5;
pub(crate) const SP_CS: usize = 6;
pub(crate) const SP_LSS: usize = 9;
pub(crate) const SP_RSS: usize = 10;
pub(crate) const M_C: u32 = 1 << SP_C;
pub(crate) const M_L: u32 = 1 << SP_L;
pub(crate) const M_R: u32 = 1 << SP_R;
pub(crate) const M_LS: u32 = 1 << SP_LS;
pub(crate) const M_RS: u32 = 1 << SP_RS;
pub(crate) const M_LFE1: u32 = 1 << SP_LFE1;
pub(crate) const M_CS: u32 = 1 << SP_CS;
pub(crate) const M_LSS: u32 = 1 << SP_LSS;
pub(crate) const M_RSS: u32 = 1 << SP_RSS;

pub(crate) const SYNC_CORE_BE: u32 = 0x7FFE8001;
const SYNC_CORE_LE: u32 = 0xFE7F0180;
const SYNC_CORE_14B_BE: u32 = 0x1FFFE800;
const SYNC_CORE_14B_LE: u32 = 0xFF1F00E8;
pub(crate) const SYNC_XCH: u32 = 0x5A5A5A5A;
pub(crate) const SYNC_XXCH: u32 = 0x47004A03;
pub(crate) const SYNC_X96: u32 = 0x1D95F262;
pub(crate) const SYNC_XBR: u32 = 0x655E315E;
pub(crate) const SYNC_XLL: u32 = 0x41A29547;
pub(crate) const SYNC_SUBSTREAM: u32 = 0x64582025;
pub(crate) const SYNC_REV1AUX: u32 = 0x9A1105A0;

// ---------- framing

#[derive(Clone, Copy, PartialEq, Debug)]
enum Word { Be16, Le16, Be14, Le14 }

/// The sync word format at the start of `h` (at least 6 bytes), if any.
fn sync_at(h: &[u8]) -> Option<Word> {
    if h.len() < 6 { return None; }
    let w = u32::from_be_bytes(h[0..4].try_into().unwrap());
    match w {
        SYNC_CORE_BE | SYNC_SUBSTREAM => Some(Word::Be16),
        SYNC_CORE_LE => Some(Word::Le16),
        SYNC_CORE_14B_BE if h[4] == 0x07 && h[5] & 0xf0 == 0xf0 => Some(Word::Be14),
        SYNC_CORE_14B_LE if h[4] & 0xf0 == 0xf0 && h[5] == 0x07 => Some(Word::Le14),
        _ => None,
    }
}

/// Raw bytes in `fmt` to the big-endian 16-bit form the decoder reads.
fn to_be(fmt: Word, src: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    match fmt {
        Word::Be16 => dst.extend_from_slice(src),
        Word::Le16 => {
            for c in src.chunks(2) {
                if c.len() == 2 { dst.push(c[1]); dst.push(c[0]); } else { dst.push(0); dst.push(c[0]); }
            }
        }
        Word::Be14 | Word::Le14 => {
            let (mut acc, mut n) = (0u64, 0u32);
            for c in src.chunks_exact(2) {
                let w = if fmt == Word::Be14 { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) } & 0x3fff;
                acc = (acc << 14) | w as u64;
                n += 14;
                while n >= 8 { n -= 8; dst.push((acc >> n) as u8); }
            }
            if n > 0 { dst.push((acc << (8 - n)) as u8); }
        }
    }
}

/// The size in raw bytes of the frame starting with `h` (raw, in `fmt`): the core frame plus the extension substream
/// after it, or the substream alone. None when it isn't a valid frame start.
fn frame_size(fmt: Word, h: &[u8]) -> Option<usize> {
    let mut be = Vec::with_capacity(32);
    let n = match fmt { Word::Be14 | Word::Le14 => h.len().min(24), _ => h.len().min(20) };
    to_be(fmt, &h[..n], &mut be);
    let w = u32::from_be_bytes(be.get(0..4)?.try_into().unwrap());
    if w == SYNC_SUBSTREAM { return xll::exss_frame_size(&be); }
    let hd = core::parse_header(&mut bits::Bits::new(&be))?;
    let _ = hd.normal_frame;
    Some(match fmt { Word::Be16 | Word::Le16 => hd.frame_size, _ => (hd.frame_size * 16 + 13) / 14 })
}

/// Where the audio is: the byte range of the stream.
struct Layout { start: u64, end: u64 }

fn container(f: &mut std::fs::File, len: u64) -> Result<Layout, String> {
    let mut h = [0u8; 16];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    if f.read_exact(&mut h).is_err() || &h[0..8] != b"DTSHDHDR" {
        return Ok(Layout { start: 0, end: len });
    }
    let mut pos = 0u64;
    let mut data = None;
    while pos + 16 <= len {
        f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        if f.read_exact(&mut h).is_err() { break; }
        let size = u64::from_be_bytes(h[8..16].try_into().unwrap());
        if size > (1u64 << 61) { break; }
        let body = pos + 16;
        match &h[0..8] {
            b"STRMDATA" => { data = Some((body, (body + size).min(len))); }
            _ => {}
        }
        pos = body.saturating_add(size);
    }
    let (start, end) = data.ok_or("no DTS-HD stream data")?;
    Ok(Layout { start, end })
}

/// The frames of the stream: (offset, raw length). Scans header to header, resyncing on damage.
fn index(f: &mut std::fs::File, lay: &Layout) -> Result<(Word, Vec<(u64, u32)>), String> {
    let mut r = std::io::BufReader::with_capacity(1 << 16, &mut *f);
    let mut pos = lay.start;
    r.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
    let mut win = vec![0u8; 0];
    let mut win_at = pos;
    // a sliding window over the file, refilled as the scan advances
    let fill = |r: &mut std::io::BufReader<&mut std::fs::File>, win: &mut Vec<u8>, win_at: &mut u64, at: u64, need: usize| -> bool {
        if at >= *win_at && at + need as u64 <= *win_at + win.len() as u64 { return true; }
        let want = (need.max(1 << 16)) as u64;
        let n = want.min(lay.end.saturating_sub(at)) as usize;
        if n < need { return false; }
        win.resize(n, 0);
        if r.seek(SeekFrom::Start(at)).is_err() || r.read_exact(win).is_err() { return false; }
        *win_at = at;
        true
    };
    // find the first frame (within the first MiB)
    let mut fmt = None;
    let limit = (lay.start + (1 << 20)).min(lay.end);
    while pos + 24 <= limit {
        if !fill(&mut r, &mut win, &mut win_at, pos, 24) { break; }
        let o = (pos - win_at) as usize;
        if let Some(w) = sync_at(&win[o..]) {
            if frame_size(w, &win[o..o + 24]).is_some() { fmt = Some(w); break; }
        }
        pos += 1;
    }
    let fmt = fmt.ok_or("no DTS frame found")?;
    let mut frames: Vec<(u64, u32)> = Vec::new();
    loop {
        if pos + 24 > lay.end || !fill(&mut r, &mut win, &mut win_at, pos, 24) { break; }
        let o = (pos - win_at) as usize;
        let Some(core) = (if sync_at(&win[o..]) == Some(fmt) || (fmt == Word::Be16 && sync_at(&win[o..]).is_some()) { frame_size(fmt, &win[o..o + 24]) } else { None }) else {
            // lost sync: look for the next frame start
            let mut p = pos + 1;
            let mut found = false;
            while p + 24 <= lay.end {
                if !fill(&mut r, &mut win, &mut win_at, p, 24) { break; }
                let o = (p - win_at) as usize;
                if sync_at(&win[o..]) == Some(fmt) || (fmt == Word::Be16 && sync_at(&win[o..]) == Some(Word::Be16)) {
                    if frame_size(fmt, &win[o..o + 24]).is_some() { found = true; break; }
                }
                p += if fmt == Word::Be16 { 1 } else { 2 };
            }
            if !found { break; }
            pos = p;
            continue;
        };
        let mut total = core as u64;
        // a core frame may be followed by its extension substream (4-byte aligned)
        if fmt == Word::Be16 && u32::from_be_bytes(win[o..o + 4].try_into().unwrap()) == SYNC_CORE_BE {
            let at = pos + ((core as u64 + 3) & !3);
            if at + 16 <= lay.end && fill(&mut r, &mut win, &mut win_at, at, 16) {
                let q = (at - win_at) as usize;
                if let Some(es) = xll::exss_frame_size(&win[q..q + 16]) { total = at - pos + es as u64; }
            }
        }
        if pos + total > lay.end {
            // a truncated last frame: still worth its core when that is whole (it plays lossy, as in FFmpeg)
            if total > core as u64 && pos + core as u64 <= lay.end { frames.push((pos, (lay.end - pos) as u32)); }
            break;
        }
        // the next frame starts at the end, or shortly after (padding)
        let mut next = pos + total;
        let mut p = next;
        while p + 6 <= lay.end && p < pos + total + 64 {
            if !fill(&mut r, &mut win, &mut win_at, p, 6) { break; }
            let q = (p - win_at) as usize;
            if sync_at(&win[q..]).is_some() { next = p; break; }
            p += 1;
        }
        frames.push((pos, (next - pos).min(u32::MAX as u64) as u32));
        pos = next;
    }
    if frames.is_empty() { return Err("no complete DTS frame".into()); }
    Ok((fmt, frames))
}

// ---------- decoding

const PACKET_CORE: u32 = 1;
const PACKET_EXSS: u32 = 2;
const PACKET_XLL: u32 = 4;
const PACKET_RECOVERY: u32 = 0x10;
const PACKET_RESIDUAL: u32 = 0x20;

/// A decoded frame: planes per DTS speaker, integer (MA / fallback) or float.
enum Pcm { Int { bits: u32 }, Float }

struct Decoder {
    core: core::Core,
    exss: xll::Exss,
    xll: xll::Xll,
    packet: u32,
    fplanes: Vec<Vec<f32>>,
    mask: u32,
    rate: u32,
    nsamples: usize,
    kind: Pcm,
}

impl Decoder {
    fn new() -> Decoder {
        Decoder { core: core::Core::new(), exss: xll::Exss::default(), xll: xll::Xll::new(), packet: 0, fplanes: vec![Vec::new(); 32], mask: 0, rate: 0, nsamples: 0, kind: Pcm::Float }
    }
    fn flush(&mut self) {
        self.core.flush();
        self.xll.flush();
        self.packet &= 0x0f;
    }
    /// Decodes one frame (big-endian form). Ok: `mask`/`rate`/`nsamples`/`kind` and the planes describe it.
    /// `quiet` parses only (no synthesis, no output): enough to carry the predictor histories and the lossless
    /// stream's smoothing buffer across frames that are not heard.
    fn decode(&mut self, input: &[u8], quiet: bool) -> Result<(), ()> {
        if input.len() < 16 { return Err(()); }
        let prev = self.packet;
        self.packet = 0;
        let mut exss_data: &[u8] = &[];
        let mut core_data: &[u8] = &[];
        let w = u32::from_be_bytes(input[0..4].try_into().unwrap());
        if w == SYNC_CORE_BE {
            self.core.parse(input)?;
            self.packet |= PACKET_CORE;
            let fs = (self.core.frame_size + 3) & !3;
            core_data = &input[..self.core.frame_size.min(input.len())];
            if input.len() > fs + 4 { exss_data = &input[fs..]; }
        } else {
            exss_data = input;
        }
        let mut asset = None;
        if exss_data.len() >= 4 && u32::from_be_bytes(exss_data[0..4].try_into().unwrap()) == SYNC_SUBSTREAM {
            if self.exss.parse(exss_data).is_some() {
                self.packet |= PACKET_EXSS;
                asset = Some(self.exss.asset.clone());
            }
        }
        if let Some(a) = &asset {
            if a.extension_mask & core::EXSS_XLL != 0 {
                match self.xll.parse(exss_data, a) {
                    Ok(()) => self.packet |= PACKET_XLL,
                    Err(xll::Err::Again) => {
                        if prev & PACKET_XLL != 0 && self.packet & PACKET_CORE != 0 { self.packet |= PACKET_XLL | PACKET_RECOVERY; }
                    }
                    Err(_) => {}
                }
            }
        }
        if self.packet & PACKET_CORE != 0 {
            self.core.parse_exss(core_data, exss_data, asset.as_ref(), self.packet & PACKET_XLL != 0);
        }
        if quiet {
            if self.packet & (PACKET_XLL | PACKET_CORE) == (PACKET_XLL | PACKET_CORE) { self.packet |= PACKET_RESIDUAL; }
            return Ok(());
        }
        if self.packet & PACKET_XLL != 0 {
            let has_core = self.packet & PACKET_CORE != 0;
            if has_core {
                let x96 = if self.xll_freq0() == 96000 && self.core.sample_rate == 48000 { 1 } else { -1 };
                self.core.filter_fixed(x96)?;
                if prev & PACKET_RESIDUAL == 0 && self.xll.nreschsets > 0 && self.xll.nchsets_pub > 1 { self.packet |= PACKET_RECOVERY; }
                self.packet |= PACKET_RESIDUAL;
            }
            let rec = self.packet & PACKET_RECOVERY != 0;
            match self.xll.filter(if has_core { Some(&self.core) } else { None }, rec) {
                Ok(()) => {
                    self.mask = self.xll.output_mask;
                    self.rate = self.xll.rate;
                    self.nsamples = self.xll.nsamples;
                    self.kind = Pcm::Int { bits: self.xll.storage_bits };
                    return Ok(());
                }
                Err(_) if has_core => {
                    // the lossy core in its fixed point form, as the stream's integer format
                    self.mask = self.core.ch_mask;
                    self.rate = self.core.output_rate;
                    self.nsamples = self.core.npcmsamples;
                    for s in 0..32 {
                        self.xll.out[s].clear();
                        if self.mask & (1 << s) != 0 { self.xll.out[s].extend_from_slice(&self.core.out[s]); }
                    }
                    self.kind = Pcm::Int { bits: 24 };
                    return Ok(());
                }
                Err(_) => return Err(()),
            }
        } else if self.packet & PACKET_CORE != 0 {
            let mut planes = std::mem::take(&mut self.fplanes);
            let r = self.core.filter_float(&mut planes);
            self.fplanes = planes;
            self.nsamples = r?;
            self.mask = self.core.ch_mask;
            self.rate = self.core.output_rate;
            self.kind = Pcm::Float;
            return Ok(());
        }
        Err(())
    }
    fn xll_freq0(&self) -> u32 { self.xll.freq0() }
}

/// The DTS speakers of a mask in WAV channel order (FFmpeg's dca2wav mapping).
fn wav_order(mask: u32) -> Vec<usize> {
    const NORM: [u8; 28] = [2, 0, 1, 9, 10, 3, 8, 4, 5, 9, 10, 6, 7, 12, 13, 14, 3, 6, 7, 11, 12, 14, 16, 15, 17, 8, 4, 5];
    const WIDE: [u8; 28] = [2, 0, 1, 4, 5, 3, 8, 4, 5, 9, 10, 6, 7, 12, 13, 14, 3, 6, 7, 11, 12, 14, 16, 15, 17, 8, 4, 5];
    let wide = mask == (M_C | M_L | M_R | M_LS | M_RS | 1 << 17 | 1 << 18) || mask == (M_C | M_L | M_R | M_LS | M_RS | M_LFE1 | 1 << 17 | 1 << 18);
    let t = if wide { &WIDE } else { &NORM };
    let mut slot = [usize::MAX; 18];
    for d in 0..28 {
        if mask & (1 << d) != 0 {
            let w = t[d] as usize;
            if slot[w] == usize::MAX { slot[w] = d; }
        }
    }
    slot.iter().copied().filter(|&d| d != usize::MAX).collect()
}

pub struct Dts {
    file: std::io::BufReader<std::fs::File>,
    file_pos: u64,
    fmt: Word,
    frames: Vec<(u64, u32)>,
    next: usize,
    dec: Decoder,
    order: Vec<usize>,
    rate: u32,
    bits: u16,
    raw: Vec<u8>,
    be: Vec<u8>,
    /// samples (per channel) still to drop from the decoded stream, and still to give
    skip: u64,
    left: u64,
    spf: u64,
    /// frames before this one are parsed only (seek preroll)
    quiet_end: usize,
}

/// Frames parsed (not synthesised) before a seek target.
const PARSE_PREROLL: u64 = 64;

struct Opened { s: Dts, total: u64 }

fn open_stream(path: &Path) -> Result<Opened, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let lay = container(&mut f, len)?;
    let (fmt, frames) = index(&mut f, &lay)?;
    let mut s = Dts {
        file: std::io::BufReader::with_capacity(1 << 18, f), file_pos: u64::MAX, fmt, frames, next: 0, dec: Decoder::new(),
        order: Vec::new(), rate: 0, bits: 0, raw: Vec::new(), be: Vec::new(), skip: 0, left: u64::MAX, spf: 0, quiet_end: 0,
    };
    // the first frame that decodes says what the stream is
    let mut ok = false;
    for i in 0..s.frames.len().min(64) {
        if s.load(i) && s.dec.decode(&s.be, false).is_ok() && s.dec.nsamples > 0 { ok = true; break; }
    }
    if !ok { return Err("no decodable DTS frame".into()); }
    s.order = wav_order(s.dec.mask);
    s.rate = s.dec.rate;
    s.bits = match s.dec.kind { Pcm::Int { bits } => bits as u16, Pcm::Float => 0 };
    s.spf = s.dec.nsamples as u64;
    if s.order.is_empty() || s.rate == 0 { return Err("unsupported DTS stream".into()); }
    // the DTS-HD header's padding fields are left alone, as FFmpeg and the reference decoder do: every frame plays
    let total = s.frames.len() as u64 * s.spf;
    Ok(Opened { s, total })
}

impl Dts {
    /// Reads frame i into `be` (big-endian form). False on a read error.
    fn load(&mut self, i: usize) -> bool {
        let (off, len) = self.frames[i];
        if self.file_pos != off {
            if self.file.seek(SeekFrom::Start(off)).is_err() { return false; }
        }
        self.raw.resize(len as usize, 0);
        if self.file.read_exact(&mut self.raw).is_err() { self.file_pos = u64::MAX; return false; }
        self.file_pos = off + len as u64;
        to_be(self.fmt, &self.raw, &mut self.be);
        true
    }

    fn seek_to(&mut self, frame: u64) {
        // Start earlier and drop what comes before the wanted frame. The subband ADPCM predictors feed back across
        // frames, so their history needs many frames to settle to a continuous decode's: those are only parsed
        // (cheap). The last two are decoded in full for the QMF and LFE histories and the lossless residual's
        // view of the core.
        let parse = PARSE_PREROLL;
        let fi = (frame / self.spf).min(self.frames.len() as u64);
        let full = fi.saturating_sub(2);
        let start = full.saturating_sub(parse);
        self.dec.flush();
        self.dec.packet = 0;
        self.next = start as usize;
        self.quiet_end = full as usize;
        self.skip = frame - full * self.spf;
    }
}

impl Stream for Dts {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.order.len() as u16 }
    fn bits(&self) -> u16 { self.bits }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.order.len();
        loop {
            if self.left == 0 || self.next >= self.frames.len() { return false; }
            let i = self.next;
            self.next += 1;
            if i < self.quiet_end {
                if !(self.load(i) && self.dec.decode(&self.be, true).is_ok()) { self.dec.packet = 0; }
                continue;
            }
            // a frame at another rate than the stream's (a lossless stream's cut last frame, lossy) plays as silence
            let ok = self.load(i) && self.dec.decode(&self.be, false).is_ok() && self.dec.rate == self.rate;
            let n = if ok { self.dec.nsamples } else { self.spf as usize };
            let drop = self.skip.min(n as u64) as usize;
            self.skip -= drop as u64;
            let give = ((n - drop) as u64).min(self.left) as usize;
            if give == 0 { continue; }
            self.left -= give as u64;
            let base = out.len();
            out.resize(base + give * ch, 0.0);
            if !ok { return true; } // a damaged frame plays as silence, keeping the timing
            let d = &self.dec;
            for (c, &spk) in self.order.iter().enumerate() {
                match d.kind {
                    Pcm::Float => {
                        let p = plane(&d.fplanes, spk, n);
                        if p.len() < n { continue; }
                        for k in 0..give { out[base + k * ch + c] = p[drop + k]; }
                    }
                    Pcm::Int { bits } => {
                        let p = plane(&d.xll.out, spk, n);
                        if p.len() < n { continue; }
                        // the stream's integer scale (a fallback frame is 24-bit)
                        let sc = 1.0 / (1u32 << (if self.bits != 0 { self.bits as u32 } else { bits } - 1)) as f32;
                        let shift = if self.bits == 16 && bits == 24 { 8 } else { 0 };
                        for k in 0..give { out[base + k * ch + c] = (p[drop + k] >> shift) as f32 * sc; }
                    }
                }
            }
            return true;
        }
    }
}

/// A speaker's plane, or its twin's when the frame has that instead (a lossy core frame of a lossless stream codes
/// the side pair as Ls/Rs where the stream's layout says Lss/Rss).
fn plane<T>(planes: &[Vec<T>], spk: usize, n: usize) -> &[T] {
    if planes[spk].len() >= n { return &planes[spk]; }
    let twin = match spk { SP_LSS => SP_LS, SP_RSS => SP_RS, SP_LS => SP_LSS, SP_RS => SP_RSS, _ => spk };
    &planes[twin]
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let Opened { mut s, total } = open_stream(path)?;
    let want = ((at.max(0.0) * s.rate as f64).round() as u64).min(total);
    s.seek_to(want);
    s.left = total - want;
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let o = open_stream(path).ok()?;
    Some(Info { secs: o.total as f64 / o.s.rate as f64, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DTS_PROBE=<file;file...>: probe lengths and the time a seek takes.
    #[test]
    #[ignore]
    fn probe_and_seek_time() {
        let Ok(v) = std::env::var("DTS_PROBE") else { return };
        for p in v.split(';') {
            let t = std::time::Instant::now();
            let i = probe(Path::new(p)).unwrap();
            let tp = t.elapsed().as_secs_f64();
            let t = std::time::Instant::now();
            let (mut s, at) = open(Path::new(p), i.secs * 0.6).unwrap();
            let mut out = Vec::new();
            s.read(&mut out);
            println!("PROBE {p} secs {:.6} rate {} frames {} | probe {:.1} ms, seek+first read {:.1} ms (landed {at})", i.secs, s.rate(), (i.secs * s.rate() as f64).round(), tp * 1e3, t.elapsed().as_secs_f64() * 1e3);
        }
    }

    /// DTS_BENCH=<file>: decode speed, without writing anything.
    #[test]
    #[ignore]
    fn bench() {
        let Ok(p) = std::env::var("DTS_BENCH") else { return };
        let t = std::time::Instant::now();
        let (mut s, _) = open(Path::new(&p), 0.0).unwrap();
        let t_open = t.elapsed().as_secs_f64();
        let mut v = Vec::new();
        let mut n = 0usize;
        while { v.clear(); s.read(&mut v) } { n += v.len(); }
        let el = t.elapsed().as_secs_f64();
        let secs = n as f64 / s.channels() as f64 / s.rate() as f64;
        println!("{p}: {secs:.1} s audio, open {:.3} s, total {el:.3} s, {:.0}x realtime", t_open, secs / el);
    }
}

#[cfg(test)]
mod prof {
    use super::*;
    #[test]
    #[ignore]
    fn stages() {
        let Ok(p) = std::env::var("DTS_BENCH") else { return };
        let mut f = std::fs::File::open(&p).unwrap();
        let len = f.metadata().unwrap().len();
        let lay = container(&mut f, len).unwrap();
        let (fmt, frames) = index(&mut f, &lay).unwrap();
        let mut bufs = Vec::new();
        for &(o, l) in &frames {
            let mut raw = vec![0u8; l as usize];
            f.seek(SeekFrom::Start(o)).unwrap();
            f.read_exact(&mut raw).unwrap();
            let mut be = Vec::new();
            to_be(fmt, &raw, &mut be);
            bufs.push(be);
        }
        let mut d = Decoder::new();
        let mut t = [0f64; 5];
        for be in &bufs {
            let t0 = std::time::Instant::now();
            d.core.parse(be).unwrap();
            let t1 = std::time::Instant::now();
            let fs = (d.core.frame_size + 3) & !3;
            let ex: &[u8] = if be.len() > fs + 4 { &be[fs..] } else { &[] };
            let mut asset = None;
            if ex.len() > 4 && d.exss.parse(ex).is_some() { asset = Some(d.exss.asset.clone()); }
            let mut x = false;
            if let Some(a) = &asset { if a.extension_mask & core::EXSS_XLL != 0 { x = d.xll.parse(ex, a).is_ok(); } }
            let t2 = std::time::Instant::now();
            d.core.parse_exss(&be[..d.core.frame_size], ex, asset.as_ref(), x);
            let t3 = std::time::Instant::now();
            if x {
                d.core.filter_fixed(-1).unwrap();
                let t4 = std::time::Instant::now();
                d.xll.filter(Some(&d.core), false).unwrap();
                t[3] += (t4 - t3).as_secs_f64();
                t[4] += t4.elapsed().as_secs_f64();
            } else {
                let mut pl = std::mem::take(&mut d.fplanes);
                d.core.filter_float(&mut pl).unwrap();
                d.fplanes = pl;
                t[3] += t3.elapsed().as_secs_f64();
            }
            t[0] += (t1 - t0).as_secs_f64();
            t[1] += (t2 - t1).as_secs_f64();
            t[2] += (t3 - t2).as_secs_f64();
        }
        println!("core parse {:.3}  exss+xll parse {:.3}  core ext {:.3}  core filter {:.3}  xll filter {:.3}", t[0], t[1], t[2], t[3], t[4]);
    }
}
