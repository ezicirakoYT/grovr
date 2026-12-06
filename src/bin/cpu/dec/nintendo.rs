//! Nintendo's stream and wave formats: BRSTM (Wii), BCSTM (3DS), BFSTM (Wii U / Switch), BCWAV / BFWAV (3DS / Wii U,
//! Switch), BWAV (Switch) and the standard .dsp (DSPADPCM.exe's 96-byte header: mono, or its multi-channel form with
//! the channel count and interleave in the header's spare words, one header per channel, then the interleaved data).
//! Codecs: DSP-ADPCM (8-byte frames of 14 samples: a predictor / scale byte then 14 nibbles, 8 coefficient pairs per
//! channel), PCM8 and PCM16 (the container's byte order).
//!
//! The streams keep their channels interleaved block by block and carry each block's starting history (the ADPC /
//! SEEK table), so a seek decodes from the start of the block it lands in. The table is used only once two blocks
//! decoded from it end on the history it gives for the next one (which also settles its byte order: big-endian BFSTMs
//! have been seen with little-endian tables); without it, and for the waves (each channel stored whole), a seek
//! decodes from the start, or from the latest block start an earlier stream of the same file passed (the histories
//! decoded at block starts are kept for the last few files). Loops are ignored: a file plays once through, to its header's sample count. Several tracks:
//! the first track's channels. No tags.
use super::{Info, Stream};
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

pub const EXTS: &[&str] = &["brstm", "bcstm", "bfstm", "bwav", "bcwav", "bfwav", "dsp"];

/// The most frames one read hands out.
const CHUNK: usize = 16384;
/// DSP rounding: 1024 (half of 2^11) added before the shift, as Nintendo's decoder (and dsptool, vgmstream) do.
/// FFmpeg's adpcm_thp leaves it out, so its output can sit an LSB or so away from this one.
const ROUND: i64 = 1024;
/// The most channels a file may have, and the most that play.
const MAX_STORED: usize = 64;
const MAX_OUT: usize = 16;

/// A file as it was: path, length, modification time.
type Key = (PathBuf, u64, Option<SystemTime>);
/// The DSP history at the start of each block (per played channel) that streams decoded continuously, for the last
/// few files whose own table couldn't be used.
static KNOWN: Mutex<Vec<(Key, Vec<(i32, i32)>)>> = Mutex::new(Vec::new());
const KNOWN_FILES: usize = 8;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Codec {
    Pcm8,
    Pcm16 { le: bool },
    Dsp,
}

impl Codec {
    /// Bytes holding `n` samples of one channel.
    fn bytes(self, n: u64) -> u64 {
        match self { Codec::Pcm8 => n, Codec::Pcm16 { .. } => n * 2, Codec::Dsp => n.div_ceil(14) * 8 }
    }
    /// Whole samples in `b` bytes of one channel (a DSP frame cut short still gives the samples it holds).
    fn samples(self, b: u64) -> u64 {
        match self { Codec::Pcm8 => b, Codec::Pcm16 { .. } => b / 2, Codec::Dsp => b / 8 * 14 + (b % 8).saturating_sub(1) * 2 }
    }
}

/// One channel's DSP coefficients and the history before its first sample.
#[derive(Clone, Copy, Default, Debug)]
struct Chan {
    coef: [i32; 16],
    h1: i32,
    h2: i32,
}

#[derive(Debug)]
enum Layout {
    /// Blocks of `bsize` bytes per channel, the channels one after another in each block; the last block's channels
    /// are `last` bytes apart.
    Blocks { start: u64, bsize: u64, nch: u64, last: u64, nblocks: u64 },
    /// Each channel whole, from its own offset.
    Planar { offs: Vec<u64> },
}

/// The history (yn1, yn2) of every channel at every `interval` samples: 4 bytes per channel per entry.
#[derive(Debug)]
struct Table {
    raw: Vec<u8>,
    interval: u64,
    nch: u64,
    le: bool,
}

impl Table {
    fn bytes(&self, s: u64, c: usize) -> Option<[u8; 4]> {
        if self.interval == 0 || s % self.interval != 0 { return None; }
        let i = usize::try_from((s / self.interval).checked_mul(self.nch)?.checked_add(c as u64)?.checked_mul(4)?).ok()?;
        self.raw.get(i..i.checked_add(4)?)?.try_into().ok()
    }
    fn hist(&self, s: u64, c: usize) -> Option<(i32, i32)> { self.hist_in(s, c, self.le) }
    fn hist_in(&self, s: u64, c: usize, le: bool) -> Option<(i32, i32)> {
        let b = self.bytes(s, c)?;
        let g = |x: [u8; 2]| (if le { i16::from_le_bytes(x) } else { i16::from_be_bytes(x) }) as i32;
        Some((g([b[0], b[1]]), g([b[2], b[3]])))
    }
}

#[derive(Debug)]
struct Hdr {
    rate: u32,
    codec: Codec,
    frames: u64,
    /// samples per block (for the waves, a block size of Grovr's choosing)
    spb: u64,
    layout: Layout,
    /// the stored channels that play, in order
    sel: Vec<usize>,
    /// per stored channel (DSP only)
    chans: Vec<Chan>,
    table: Option<Table>,
}

impl Hdr {
    /// Where block `b` of stored channel `c` starts.
    fn off(&self, c: usize, b: u64) -> u64 {
        match &self.layout {
            Layout::Blocks { start, bsize, nch, last, nblocks } => {
                let stride = if b + 1 >= *nblocks { *last } else { *bsize };
                start.saturating_add(b.saturating_mul(*bsize).saturating_mul(*nch)).saturating_add(c as u64 * stride)
            }
            Layout::Planar { offs } => offs[c].saturating_add(self.codec.bytes(b.saturating_mul(self.spb))),
        }
    }
    fn block_len(&self, b: u64) -> u64 { self.spb.min(self.frames.saturating_sub(b.saturating_mul(self.spb))) }
    /// Samples of block `b` the file holds for every played channel.
    fn held(&self, b: u64, len: u64) -> u64 {
        let n = self.block_len(b);
        self.sel.iter().map(|&c| self.codec.samples(len.saturating_sub(self.off(c, b))).min(n)).min().unwrap_or(0)
    }
    /// The frames a file of `len` bytes holds (fewer than the header's when it was cut short).
    fn avail(&self, len: u64) -> u64 {
        let nb = self.frames.div_ceil(self.spb);
        // the first block not whole (a later block always lies further into the file than an earlier one)
        let (mut lo, mut hi) = (0u64, nb);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.held(mid, len) == self.block_len(mid) { lo = mid + 1 } else { hi = mid }
        }
        if lo >= nb { self.frames } else { lo * self.spb + self.held(lo, len) }
    }
}

/// Reads up to `buf.len()` bytes (fewer only at the end of the file or on an error); the count read.
fn fill(f: &mut File, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n
}

/// Bounds-checked reads of a header, in its byte order.
struct R<'a> {
    b: &'a [u8],
    le: bool,
}

impl R<'_> {
    fn get<const N: usize>(&self, o: u64) -> Option<[u8; N]> {
        let o = usize::try_from(o).ok()?;
        self.b.get(o..o.checked_add(N)?)?.try_into().ok()
    }
    fn u8(&self, o: u64) -> Option<u8> { self.get::<1>(o).map(|x| x[0]) }
    fn u16(&self, o: u64) -> Option<u16> { self.get(o).map(|x| if self.le { u16::from_le_bytes(x) } else { u16::from_be_bytes(x) }) }
    fn u32(&self, o: u64) -> Option<u32> { self.get(o).map(|x| if self.le { u32::from_le_bytes(x) } else { u32::from_be_bytes(x) }) }
    fn i16(&self, o: u64) -> Option<i32> { self.u16(o).map(|v| v as i16 as i32) }
    fn tag(&self, o: u64, t: &[u8; 4]) -> bool { self.get::<4>(o).is_some_and(|x| &x == t) }
    /// Up to `n` bytes from `o` (as many as the header holds).
    fn slice(&self, o: u64, n: u64) -> Vec<u8> {
        let o = (o.min(self.b.len() as u64)) as usize;
        self.b[o..(o as u64).saturating_add(n).min(self.b.len() as u64) as usize].to_vec()
    }
    /// 16 coefficients at `o`, the history (yn1, yn2) at `hist`.
    fn chan(&self, o: u64, hist: u64) -> Option<Chan> {
        let mut coef = [0i32; 16];
        for (i, c) in coef.iter_mut().enumerate() { *c = self.i16(o + 2 * i as u64)?; }
        Some(Chan { coef, h1: self.i16(hist)?, h2: self.i16(hist + 2)? })
    }
}

/// A NintendoWare reference: `base` + a signed offset (-1: none).
fn rel(base: u64, o: u32) -> Option<u64> {
    if o == u32::MAX { return None; }
    u64::try_from(base as i64 + o as i32 as i64).ok()
}

/// What a container's header gives, before checking.
struct Raw {
    le: bool,
    /// 0 PCM8, 1 PCM16, 2 DSP-ADPCM; anything else unsupported
    codec: u8,
    rate: u32,
    total: u64,
    nch: usize,
    spb: u64,
    last_samples: u64,
    layout: Layout,
    sel: Vec<usize>,
    chans: Vec<Chan>,
    table: Option<Table>,
}

/// BRSTM: an "RSTM" header pointing at HEAD (stream info, tracks, channels: references from HEAD + 8), ADPC (the
/// block histories) and DATA.
fn rstm(r: &R) -> Option<Raw> {
    let head = r.u32(0x10)? as u64;
    if !r.tag(head, b"HEAD") { return None; }
    let base = head + 8;
    let refo = |i: u64| r.u32(head + 0x0C + 8 * i).map(|o| base + o as u64);
    let si = refo(0)?;
    let codec = r.u8(si)?;
    let nch = r.u8(si + 2)? as usize;
    let rate = r.u16(si + 4)? as u32;
    let total = r.u32(si + 0x0C)? as u64;
    let mut start = r.u32(si + 0x10)? as u64;
    if start == 0 { start = r.u32(0x20)? as u64 + 0x20; }
    let (nblocks, bsize, spb) = (r.u32(si + 0x14)? as u64, r.u32(si + 0x18)? as u64, r.u32(si + 0x1C)? as u64);
    let (last_samples, last) = (r.u32(si + 0x24)? as u64, r.u32(si + 0x28)? as u64);
    let mut chans = Vec::new();
    if codec == 2 {
        let ct = refo(2)?;
        for i in 0..nch.min(MAX_STORED) as u64 {
            let ci = base + r.u32(ct + 8 + 8 * i)? as u64;
            let ai = base + r.u32(ci + 4)? as u64;
            // coefficients, gain, predictor / scale, yn1, yn2, then the loop's
            chans.push(r.chan(ai, ai + 0x24)?);
        }
    }
    // the first track: type 0 is (channels, indices…), type 1 has volume, pan and 6 more bytes first
    let sel = refo(1).and_then(|tt| {
        if r.u8(tt)? == 0 { return None; }
        let ti = base + r.u32(tt + 8)? as u64;
        let at = if r.u8(tt + 1)? == 0 { ti } else { ti + 8 };
        (0..r.u8(at)? as u64).map(|j| r.u8(at + 1 + j).map(|x| x as usize)).collect::<Option<Vec<_>>>()
    });
    let table = (codec == 2 && r.u32(si + 0x30) == Some(4)).then(|| {
        let a = r.u32(0x18)? as u64;
        if !r.tag(a, b"ADPC") { return None; }
        Some(Table { raw: r.slice(a + 8, (r.u32(a + 4)? as u64).saturating_sub(8)), interval: r.u32(si + 0x2C)? as u64, nch: nch as u64, le: r.le })
    }).flatten();
    let layout = Layout::Blocks { start, bsize, nch: nch as u64, last, nblocks };
    Some(Raw { le: r.le, codec, rate, total, nch, spb, last_samples, layout, sel: sel.unwrap_or_default(), chans, table })
}

/// The section list of the CSTM / FSTM / CWAV / FWAV header: (id, offset, size) at 0x14, 12 bytes each.
fn sections(r: &R) -> Option<Vec<(u16, u64, u64)>> {
    (0..(r.u16(0x10)? as u64).min(16)).map(|i| { let e = 0x14 + 12 * i; Some((r.u16(e)?, r.u32(e + 4)? as u64, r.u32(e + 8)? as u64)) }).collect()
}

/// BCSTM / BFSTM: sections INFO (0x4000: stream info, tracks, channels), SEEK (0x4001: the block histories) and DATA
/// (0x4002), references relative to the start of what holds them.
fn cstm(r: &R) -> Option<Raw> {
    let s = sections(r)?;
    let find = |id| s.iter().find(|x| x.0 == id).map(|x| (x.1, x.2));
    let (info, data) = (find(0x4000)?.0, find(0x4002)?.0);
    if !r.tag(info, b"INFO") { return None; }
    let base = info + 8;
    let si = rel(base, r.u32(base + 4)?)?;
    let codec = r.u8(si)?;
    let nch = r.u8(si + 2)? as usize;
    let rate = r.u32(si + 4)?;
    let total = r.u32(si + 0x0C)? as u64;
    let (nblocks, bsize, spb) = (r.u32(si + 0x10)? as u64, r.u32(si + 0x14)? as u64, r.u32(si + 0x18)? as u64);
    let (last_samples, last) = (r.u32(si + 0x20)? as u64, r.u32(si + 0x24)? as u64);
    // the sample data reference (from DATA + 8); the usual place when it isn't one
    let start = if r.u16(si + 0x30)? == 0x1F00 { data + 8 + r.u32(si + 0x34)? as u64 } else { data + 0x20 };
    let mut chans = Vec::new();
    if codec == 2 {
        let ct = rel(base, r.u32(base + 0x14)?)?;
        for i in 0..nch.min(MAX_STORED) as u64 {
            let ci = rel(ct, r.u32(ct + 8 + 8 * i)?)?;
            let di = rel(ci, r.u32(ci + 4)?)?;
            // coefficients, predictor / scale, yn1, yn2, then the loop's
            chans.push(r.chan(di, di + 0x22)?);
        }
    }
    // the first track's channel index table
    let sel = (r.u16(base + 8)? == 0x0101).then(|| {
        let tt = rel(base, r.u32(base + 0x0C)?)?;
        if r.u32(tt)? == 0 { return None; }
        let ti = rel(tt, r.u32(tt + 8)?)?;
        let bt = rel(ti, r.u32(ti + 8)?)?;
        (0..(r.u32(bt)? as u64).min(MAX_STORED as u64 + 1)).map(|j| r.u8(bt + 4 + j).map(|x| x as usize)).collect::<Option<Vec<_>>>()
    }).flatten();
    let table = (codec == 2 && r.u32(si + 0x28) == Some(4)).then(|| {
        let (o, _) = find(0x4001)?;
        if !r.tag(o, b"SEEK") { return None; }
        Some(Table { raw: r.slice(o + 8, (r.u32(o + 4)? as u64).saturating_sub(8)), interval: r.u32(si + 0x2C)? as u64, nch: nch as u64, le: r.le })
    }).flatten();
    let layout = Layout::Blocks { start, bsize, nch: nch as u64, last, nblocks };
    Some(Raw { le: r.le, codec, rate, total, nch, spb, last_samples, layout, sel: sel.unwrap_or_default(), chans, table })
}

/// BCWAV / BFWAV: sections INFO (0x7000) and DATA (0x7001); each channel's data whole, where its channel info says.
fn cwav(r: &R) -> Option<Raw> {
    let s = sections(r)?;
    let find = |id| s.iter().find(|x| x.0 == id).map(|x| x.1);
    let (info, data) = (find(0x7000)?, find(0x7001)?);
    if !r.tag(info, b"INFO") || !r.tag(data, b"DATA") { return None; }
    let codec = r.u8(info + 8)?;
    let rate = r.u32(info + 0x0C)?;
    let total = r.u32(info + 0x14)? as u64;
    let ct = info + 0x1C;
    let nch = r.u32(ct)? as usize;
    if nch > MAX_STORED { return None; }
    let (mut offs, mut chans) = (Vec::new(), Vec::new());
    for i in 0..nch as u64 {
        let ci = rel(ct, r.u32(ct + 8 + 8 * i)?)?;
        offs.push(data + 8 + r.u32(ci + 4)? as u64);
        if codec == 2 {
            let di = rel(ci, r.u32(ci + 0x0C)?)?;
            chans.push(r.chan(di, di + 0x22)?);
        }
    }
    Some(Raw { le: r.le, codec, rate, total, nch, spb: 0, last_samples: 0, layout: Layout::Planar { offs }, sel: Vec::new(), chans, table: None })
}

/// BWAV (always little-endian): a 0x10-byte header, then 0x4C bytes per channel (codec, rate, sample count,
/// coefficients, data offset, loop points, history); each channel's data whole.
fn bwav(r: &R) -> Option<Raw> {
    let nch = r.u16(0x0E)? as usize;
    if nch == 0 || nch > MAX_STORED { return None; }
    let e0 = 0x10u64;
    let (codec, rate, total) = (r.u16(e0)?, r.u32(e0 + 4)?, r.u32(e0 + 0x0C)? as u64);
    let (mut offs, mut chans) = (Vec::new(), Vec::new());
    for i in 0..nch as u64 {
        let e = e0 + 0x4C * i;
        if r.u16(e)? != codec || r.u32(e + 4)? != rate { return None; }
        offs.push(r.u32(e + 0x34)? as u64);
        chans.push(r.chan(e + 0x10, e + 0x46)?);
    }
    // 0 PCM16, 1 DSP-ADPCM, 2 Opus (not played)
    let codec = match codec { 0 => 1, 1 => 2, _ => 0x80 };
    Some(Raw { le: true, codec, rate, total, nch, spb: 0, last_samples: 0, layout: Layout::Planar { offs }, sel: Vec::new(), chans, table: None })
}

/// A standard DSP header at `o` (big-endian): (samples, nibbles, rate, predictor / scale, channel).
fn dsp_hdr(r: &R, o: u64) -> Option<(u32, u32, u32, u16, Chan)> {
    let (samples, nibbles, rate) = (r.u32(o)?, r.u32(o + 4)?, r.u32(o + 8)?);
    // looping 0 / 1, format 0 (ADPCM), a rate a GameCube or Wii could have played
    if samples == 0 || r.u16(o + 0x0C)? > 1 || r.u16(o + 0x0E)? != 0 || !(1000..=96000).contains(&rate) { return None; }
    Some((samples, nibbles, rate, r.u16(o + 0x3E)?, r.chan(o + 0x1C, o + 0x40)?))
}

/// .dsp: one standard header (mono), or (DSPADPCM.exe's multi-channel form) a header per channel with the channel
/// count at 0x4A and the interleave in 8-byte frames at 0x4C, the channels' data interleaved after the headers.
fn dsp(r: &R) -> Option<Raw> {
    let h0 = dsp_hdr(r, 0)?;
    let (ch, blk) = (r.u16(0x4A)? as u64, r.u16(0x4C)? as u64);
    let (layout, chans, spb, last_samples, nch) = if (2..=MAX_OUT as u64).contains(&ch) && blk > 0 && blk < 0xF000 {
        let hs = (0..ch).map(|i| dsp_hdr(r, 0x60 * i)).collect::<Option<Vec<_>>>()?;
        if hs.iter().any(|h| h.0 != h0.0 || h.2 != h0.2) { return None; }
        let start = 0x60 * ch;
        if r.u8(start)? as u16 != h0.3 { return None; }
        let (bsize, cbytes) = (blk * 8, Codec::Dsp.bytes(h0.0 as u64));
        let nblocks = cbytes.div_ceil(bsize);
        let spb = blk * 14;
        let layout = Layout::Blocks { start, bsize, nch: ch, last: cbytes - (nblocks - 1) * bsize, nblocks };
        (layout, hs.iter().map(|h| h.4).collect(), spb, h0.0 as u64 - (nblocks - 1) * spb, ch as usize)
    } else {
        // a second header just like the first: two channels in some other interleave (not one of these)
        if dsp_hdr(r, 0x60).is_some_and(|h| h.0 == h0.0 && h.1 == h0.1 && h.2 == h0.2) { return None; }
        if r.u8(0x60)? as u16 != h0.3 { return None; }
        (Layout::Planar { offs: vec![0x60] }, vec![h0.4], 0, 0, 1)
    };
    Some(Raw { le: false, codec: 2, rate: h0.2, total: h0.0 as u64, nch, spb, last_samples, layout, sel: Vec::new(), chans, table: None })
}

/// Checks what a header gave and settles the layout.
fn finish(kind: &str, mut x: Raw) -> Result<Hdr, String> {
    let codec = match x.codec { 0 => Codec::Pcm8, 1 => Codec::Pcm16 { le: x.le }, 2 => Codec::Dsp, c => return Err(format!("{kind}: unsupported codec {c}")) };
    if x.rate == 0 || x.rate > 768_000 { return Err(format!("{kind}: bad sample rate {}", x.rate)); }
    if x.nch == 0 || x.nch > MAX_STORED { return Err(format!("{kind}: bad channel count {}", x.nch)); }
    if codec == Codec::Dsp && x.chans.len() != x.nch { return Err(format!("{kind}: missing ADPCM coefficients")); }
    x.chans.resize(x.nch, Chan::default());
    let bad = || format!("{kind}: bad block layout");
    let (spb, frames) = match &mut x.layout {
        Layout::Blocks { bsize, nblocks, last, .. } => {
            let spb = x.spb;
            if spb == 0 || spb > 1 << 18 || (codec == Codec::Dsp && spb % 14 != 0) || *nblocks == 0 { return Err(bad()); }
            if *bsize < codec.bytes(spb) || *bsize > 1 << 24 { return Err(bad()); }
            let last_n = if (1..=spb).contains(&x.last_samples) { x.last_samples } else { spb };
            let frames = x.total.min((*nblocks - 1) * spb + last_n);
            // the last block's stride: what the header says when it holds that block's samples, else the usual
            // padding (to 32 bytes)
            let need = codec.bytes(last_n);
            if *last < need || *last > *bsize { *last = need.next_multiple_of(32).min(*bsize); }
            (spb, frames)
        }
        Layout::Planar { offs } => {
            if offs.len() != x.nch { return Err(bad()); }
            // blocks of 1024 DSP frames, or 8192 PCM samples
            (if codec == Codec::Dsp { 14336 } else { 8192 }, x.total)
        }
    };
    if !matches!(x.layout, Layout::Blocks { .. }) || codec != Codec::Dsp { x.table = None; }
    // the first track's channels when they make sense, else all of them
    let sel = if !x.sel.is_empty() && x.sel.len() <= MAX_OUT && x.sel.iter().all(|&c| c < x.nch) { x.sel } else { (0..x.nch).collect() };
    if sel.len() > MAX_OUT { return Err(format!("{kind}: {} channels", sel.len())); }
    Ok(Hdr { rate: x.rate, codec, frames, spb, layout: x.layout, sel, chans: x.chans, table: x.table })
}

fn parse(f: &mut File, len: u64) -> Result<Hdr, String> {
    let mut b = vec![0u8; len.min(1 << 20) as usize];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let n = fill(f, &mut b);
    b.truncate(n);
    if b.len() < 0x10 { return Err("file too short".into()); }
    let bom = match (b[4], b[5]) { (0xFE, 0xFF) => Some(false), (0xFF, 0xFE) => Some(true), _ => None };
    let with = |p: fn(&R) -> Option<Raw>| bom.and_then(|le| p(&R { b: &b, le }));
    let (kind, raw) = match &b[0..4] {
        b"RSTM" => ("BRSTM", with(rstm)),
        b"CSTM" => ("BCSTM", with(cstm)),
        b"FSTM" => ("BFSTM", with(cstm)),
        b"CWAV" => ("BCWAV", with(cwav)),
        b"FWAV" => ("BFWAV", with(cwav)),
        b"BWAV" => ("BWAV", bwav(&R { b: &b, le: true })),
        _ => ("DSP", dsp(&R { b: &b, le: false })),
    };
    let mut h = finish(kind, raw.ok_or_else(|| format!("not a valid {kind} file"))?)?;
    h.frames = h.frames.min(h.avail(len));
    Ok(h)
}

/// Decodes `n` samples of one channel from `src` into `out`, carrying the history `h`.
fn decode(codec: Codec, src: &[u8], n: usize, coef: &[i32; 16], h: &mut (i32, i32), round: i64, out: &mut [i16]) {
    let out = &mut out[..n];
    match codec {
        Codec::Pcm8 => for (o, &b) in out.iter_mut().zip(src) { *o = (b as i8 as i16) << 8 },
        Codec::Pcm16 { le } => for (o, s) in out.iter_mut().zip(src.chunks_exact(2)) {
            *o = if le { i16::from_le_bytes([s[0], s[1]]) } else { i16::from_be_bytes([s[0], s[1]]) }
        },
        Codec::Dsp => {
            let (mut h1, mut h2) = (h.0 as i64, h.1 as i64);
            for (fr, o) in src.chunks(8).zip(out.chunks_mut(14)) {
                let p = (fr[0] >> 4 & 7) as usize * 2;
                let (c1, c2, sh) = (coef[p] as i64, coef[p + 1] as i64, (fr[0] & 15) as u32);
                if let (Ok(fr), Ok(o)) = (<&[u8; 8]>::try_from(fr), <&mut [i16; 14]>::try_from(&mut *o)) {
                    // a whole frame: two nibbles a byte
                    for j in 0..7 {
                        let b = fr[1 + j];
                        for (k, nib) in [(b as i8 >> 4) as i64, (((b << 4) as i8) >> 4) as i64].into_iter().enumerate() {
                            let s = ((((nib << sh) << 11) + round + c1 * h1 + c2 * h2) >> 11).clamp(-32768, 32767);
                            o[2 * j + k] = s as i16;
                            h2 = h1;
                            h1 = s;
                        }
                    }
                    continue;
                }
                for (i, o) in o.iter_mut().enumerate() {
                    let b = fr[1 + i / 2];
                    let nib = if i & 1 == 0 { (b as i8) >> 4 } else { ((b << 4) as i8) >> 4 } as i64;
                    let s = ((((nib << sh) << 11) + round + c1 * h1 + c2 * h2) >> 11).clamp(-32768, 32767);
                    *o = s as i16;
                    h2 = h1;
                    h1 = s;
                }
            }
            *h = (h1 as i32, h2 as i32);
        }
    }
}

/// Whether the table's history is the history decoding gives, read in byte order `le`: two blocks, each decoded from
/// its entry, must end on the next entry. The blocks checked are the first and last whose entries read differently
/// in the two byte orders (so a run of silence can't pass for either), else the first and last blocks.
fn table_fits(h: &Hdr, f: &mut File, le: bool) -> bool {
    let Some(t) = &h.table else { return false };
    let nb = h.frames.div_ceil(h.spb);
    let odd = |b: u64| h.sel.iter().any(|&c| t.bytes(b * h.spb, c).is_some_and(|x| x[0] != x[1] || x[2] != x[3]));
    let first = (1..nb).find(|&b| odd(b)).unwrap_or(1);
    let last = (1..nb).rev().find(|&b| odd(b)).unwrap_or(nb - 1);
    let need = h.codec.bytes(h.spb) as usize;
    let (mut raw, mut pcm) = (vec![0u8; need], vec![0i16; h.spb as usize]);
    let mut checked = false;
    for b in [first, last] {
        for &c in &h.sel {
            let (Some(mut hh), Some(want)) = (t.hist_in((b - 1) * h.spb, c, le), t.hist_in(b * h.spb, c, le)) else { continue };
            if f.seek(SeekFrom::Start(h.off(c, b - 1))).is_err() || fill(f, &mut raw) < need { continue; }
            decode(h.codec, &raw, h.spb as usize, &h.chans[c].coef, &mut hh, ROUND, &mut pcm);
            if hh != want { return false; }
            checked = true;
        }
    }
    checked
}

struct Nin {
    f: File,
    h: Hdr,
    /// the next block to decode
    b: u64,
    /// frames still to drop (a seek's way into its block)
    skip: u64,
    /// per played channel
    hist: Vec<(i32, i32)>,
    /// the decoded block, channel after channel (spb samples each), `n` frames of it, `pos` handed out
    pcm: Vec<i16>,
    n: usize,
    pos: usize,
    raw: Vec<u8>,
    round: i64,
    /// the file ended inside a block
    end: bool,
    /// (DSP without a usable table) the file, and the history at each block start decoded so far, per played channel
    key: Option<Key>,
    known: Vec<(i32, i32)>,
}

impl Drop for Nin {
    /// Keeps the block-start histories for the next stream of this file.
    fn drop(&mut self) {
        let Some(key) = self.key.take() else { return };
        let Ok(mut k) = KNOWN.lock() else { return };
        if let Some(i) = k.iter().position(|x| x.0 == key) {
            if k[i].1.len() >= self.known.len() { return; }
            k.remove(i);
        }
        if k.len() >= KNOWN_FILES { k.remove(0); }
        k.push((key, std::mem::take(&mut self.known)));
    }
}

impl Nin {
    /// Decodes the next block; false at the end.
    fn next_block(&mut self) -> bool {
        let h = &self.h;
        if self.end || self.b.saturating_mul(h.spb) >= h.frames { return false; }
        let (b, spb) = (self.b, h.spb as usize);
        let n = h.block_len(b);
        let need = h.codec.bytes(n) as usize;
        let ch = h.sel.len();
        if self.key.is_some() && self.known.len() as u64 == b * ch as u64 { self.known.extend_from_slice(&self.hist); }
        let mut got_all = n;
        for (k, &c) in h.sel.iter().enumerate() {
            let got = if self.f.seek(SeekFrom::Start(h.off(c, b))).is_ok() { fill(&mut self.f, &mut self.raw[..need]) } else { 0 };
            let m = h.codec.samples(got as u64).min(n);
            got_all = got_all.min(m);
            if let Some(t) = &h.table { if let Some(x) = t.hist(b * h.spb, c) { self.hist[k] = x; } }
            decode(h.codec, &self.raw[..got], m as usize, &h.chans[c].coef, &mut self.hist[k], self.round, &mut self.pcm[k * spb..(k + 1) * spb]);
        }
        if got_all < n { self.end = true; }
        self.n = got_all as usize;
        self.pos = 0;
        self.b += 1;
        true
    }
}

impl Stream for Nin {
    fn rate(&self) -> u32 { self.h.rate }
    fn channels(&self) -> u16 { self.h.sel.len() as u16 }
    fn bits(&self) -> u16 { if let Codec::Pcm16 { .. } = self.h.codec { 16 } else { 0 } }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            if self.pos >= self.n {
                if !self.next_block() { return false; }
            } else if self.skip > 0 {
                let d = ((self.n - self.pos) as u64).min(self.skip);
                self.pos += d as usize;
                self.skip -= d;
            } else {
                break;
            }
        }
        let cnt = (self.n - self.pos).min(CHUNK);
        let (ch, spb) = (self.h.sel.len(), self.h.spb as usize);
        let base = out.len();
        out.resize(base + cnt * ch, 0.0);
        const K: f32 = 1.0 / 32768.0;
        for k in 0..ch {
            let src = &self.pcm[k * spb + self.pos..k * spb + self.pos + cnt];
            for (o, &s) in out[base + k..].iter_mut().step_by(ch).zip(src) { *o = s as f32 * K; }
        }
        self.pos += cnt;
        true
    }
}

fn open_with(path: &Path, at: f64, round: i64) -> Result<(Nin, u64), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut h = parse(&mut f, len)?;
    if let Some(le) = h.table.as_ref().map(|t| t.le) {
        let nb = h.frames.div_ceil(h.spb);
        let keep = if nb < 2 { None } else if table_fits(&h, &mut f, le) { Some(le) } else if table_fits(&h, &mut f, !le) { Some(!le) } else { None };
        match keep { Some(le) => h.table.as_mut().unwrap().le = le, None => h.table = None }
    }
    let t = ((at * h.rate as f64).round().max(0.0) as u64).min(h.frames);
    let mut b = t / h.spb;
    // DSP needs the history at the block decoding starts from: the table's, the header's (block 0), or the blocks
    // before decoded
    let mut hist: Vec<(i32, i32)> = h.sel.iter().map(|&c| (h.chans[c].h1, h.chans[c].h2)).collect();
    let (spb, ch) = (h.spb as usize, h.sel.len());
    let (mut key, mut known) = (None, Vec::new());
    if h.codec == Codec::Dsp && h.table.is_none() {
        // from the latest block start decoded before (by an earlier stream of this file), else from the start
        let k: Key = (path.to_path_buf(), len, f.metadata().ok().and_then(|m| m.modified().ok()));
        let v = if round == ROUND { KNOWN.lock().ok().and_then(|g| g.iter().find(|x| x.0 == k).map(|x| x.1.clone())) } else { None };
        if let Some(v) = v {
            let nk = (v.len() / ch) as u64;
            if b >= nk { b = nk.saturating_sub(1); }
            let i = b as usize * ch;
            if let Some(x) = v.get(i..i + ch) { hist.copy_from_slice(x); known = v[..i].to_vec(); } else { b = 0; }
        } else {
            b = 0;
        }
        if round == ROUND { key = Some(k); }
    } else if h.codec == Codec::Dsp {
        while b > 0 && !h.table.as_ref().is_some_and(|tb| h.sel.iter().all(|&c| tb.hist(b * h.spb, c).is_some())) { b -= 1; }
    }
    let need = h.codec.bytes(h.spb) as usize;
    let s = Nin { f, b, skip: t - b * h.spb, hist, pcm: vec![0; spb * ch], n: 0, pos: 0, raw: vec![0; need], round, end: false, key, known, h };
    Ok((s, t))
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (s, t) = open_with(path, at, ROUND)?;
    Ok((Box::new(s), t))
}

pub fn probe(path: &Path) -> Option<Info> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let h = parse(&mut f, len).ok()?;
    Some(Info { secs: h.frames as f64 / h.rate as f64, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A little writer in either byte order.
    struct W {
        v: Vec<u8>,
        le: bool,
    }
    impl W {
        fn new(le: bool) -> W { W { v: Vec::new(), le } }
        fn b(&mut self, x: &[u8]) -> &mut Self { self.v.extend_from_slice(x); self }
        fn u8(&mut self, x: u8) -> &mut Self { self.v.push(x); self }
        fn u16(&mut self, x: u16) -> &mut Self { let b = if self.le { x.to_le_bytes() } else { x.to_be_bytes() }; self.b(&b) }
        fn u32(&mut self, x: u32) -> &mut Self { let b = if self.le { x.to_le_bytes() } else { x.to_be_bytes() }; self.b(&b) }
        fn put32(&mut self, at: usize, x: u32) { let b = if self.le { x.to_le_bytes() } else { x.to_be_bytes() }; self.v[at..at + 4].copy_from_slice(&b); }
        fn pad(&mut self, to: usize) -> &mut Self { while self.v.len() % to != 0 { self.v.push(0); } self }
        fn zeros(&mut self, n: usize) -> &mut Self { self.v.resize(self.v.len() + n, 0); self }
        fn pos(&self) -> usize { self.v.len() }
    }

    /// Eight coefficient pairs (11-bit fixed point) a simple encoder can choose from.
    const COEFS: [i32; 16] = [0, 0, 2048, 0, 4096, -2048, 3072, -1024, 3584, -1792, 1024, 0, 3840, -1920, 3328, -1536];

    /// One channel DSP-encoded (a frame at a time, trying every predictor and scale against the reconstruction):
    /// the bytes, the decoded samples, and the history at every `every` samples.
    fn dsp_encode(x: &[i16], every: usize) -> (Vec<u8>, Vec<i16>, Vec<(i16, i16)>) {
        let (mut out, mut rec, mut hists) = (Vec::new(), Vec::new(), Vec::new());
        let (mut h1, mut h2) = (0i64, 0i64);
        for (fi, fr) in x.chunks(14).enumerate() {
            if (fi * 14) % every == 0 { hists.push((h1 as i16, h2 as i16)); }
            let mut best: Option<(i64, u8, Vec<i8>, Vec<i16>, (i64, i64))> = None;
            for p in 0..8u8 {
                let (c1, c2) = (COEFS[p as usize * 2] as i64, COEFS[p as usize * 2 + 1] as i64);
                for sc in 0..=12u8 {
                    let (mut a1, mut a2, mut err) = (h1, h2, 0i64);
                    let (mut nibs, mut r) = (Vec::new(), Vec::new());
                    for &s in fr {
                        let pred = (c1 * a1 + c2 * a2 + 1024) >> 11;
                        let nib = (((s as i64 - pred) as f64) / (1i64 << sc) as f64).round().clamp(-8.0, 7.0) as i64;
                        let y = (pred + (nib << sc)).clamp(-32768, 32767);
                        err += (s as i64 - y).pow(2);
                        nibs.push(nib as i8);
                        r.push(y as i16);
                        a2 = a1;
                        a1 = y;
                    }
                    if best.as_ref().map_or(true, |b| err < b.0) { best = Some((err, p << 4 | sc, nibs, r, (a1, a2))); }
                }
            }
            let (_, hd, nibs, r, h) = best.unwrap();
            out.push(hd);
            for i in 0..7 {
                let n = |j: usize| nibs.get(j).copied().unwrap_or(0) as u8 & 15;
                out.push(n(2 * i) << 4 | n(2 * i + 1));
            }
            rec.extend(r);
            (h1, h2) = h;
        }
        (out, rec, hists)
    }

    /// The channels of a source in a codec: per channel the bytes, the samples a decoder must give, and (DSP) the
    /// history at every `every` samples.
    struct Enc {
        codec: u8,
        data: Vec<Vec<u8>>,
        rec: Vec<Vec<i16>>,
        hist: Vec<Vec<(i16, i16)>>,
        n: usize,
    }
    fn encode(src: &[Vec<i16>], codec: u8, le: bool, every: usize) -> Enc {
        let mut e = Enc { codec, data: Vec::new(), rec: Vec::new(), hist: Vec::new(), n: src[0].len() };
        for x in src {
            let (d, r, h) = match codec {
                0 => (x.iter().map(|&s| (s >> 8) as u8).collect(), x.iter().map(|&s| (s >> 8) << 8).collect(), Vec::new()),
                1 => (x.iter().flat_map(|&s| if le { s.to_le_bytes() } else { s.to_be_bytes() }).collect(), x.clone(), Vec::new()),
                _ => dsp_encode(x, every),
            };
            e.data.push(d);
            e.rec.push(r);
            e.hist.push(h);
        }
        e
    }
    fn first_ps(e: &Enc, c: usize) -> u16 { if e.codec == 2 { e.data[c][0] as u16 } else { 0 } }
    /// The expected output: these channels' samples, interleaved, as f32.
    fn expect(e: &Enc, sel: &[usize]) -> Vec<f32> {
        (0..e.n).flat_map(|i| sel.iter().map(move |&c| e.rec[c][i] as f32 / 32768.0)).collect()
    }
    /// The DSP info: coefficients, [gain,] predictor / scale, yn1, yn2, loop predictor / scale, loop yn1, yn2.
    fn dsp_info(w: &mut W, ps: u16, gain: bool) {
        for c in COEFS { w.u16(c as i16 as u16); }
        if gain { w.u16(0); }
        w.u16(ps).u16(0).u16(0).u16(ps).u16(0).u16(0);
    }
    /// The channels cut into blocks: (bytes, block count, last block's used bytes, its padded size, its samples).
    fn blocks(e: &Enc, bsize: usize, spb: usize) -> (Vec<u8>, usize, usize, usize, usize) {
        let total = e.data[0].len();
        let nb = total.div_ceil(bsize);
        let used = total - (nb - 1) * bsize;
        let padded = used.next_multiple_of(32);
        let mut v = Vec::new();
        for b in 0..nb {
            for d in &e.data {
                let s = &d[b * bsize..((b + 1) * bsize).min(total)];
                v.extend_from_slice(s);
                if b == nb - 1 { v.resize(v.len() + padded - s.len(), 0); }
            }
        }
        (v, nb, used, padded, e.n - (nb - 1) * spb)
    }
    fn table(e: &Enc, nb: usize, le: bool) -> Vec<u8> {
        let mut w = W::new(le);
        for b in 0..nb { for h in &e.hist { let x = h.get(b).copied().unwrap_or((0, 0)); w.u16(x.0 as u16).u16(x.1 as u16); } }
        w.v
    }
    fn spb_of(codec: u8, bsize: usize) -> usize { match codec { 0 => bsize, 1 => bsize / 2, _ => bsize / 8 * 14 } }

    /// BRSTM (big-endian), its first track `track`.
    fn brstm(e: &Enc, rate: u32, bsize: usize, track: &[u8]) -> Vec<u8> {
        let spb = spb_of(e.codec, bsize);
        let nch = e.data.len();
        let (data, nb, used, padded, last_n) = blocks(e, bsize, spb);
        let mut w = W::new(false);
        w.b(b"RSTM").u16(0xFEFF).u16(0x0100).u32(0).u16(0x40).u16(if e.codec == 2 { 3 } else { 2 }).zeros(24).pad(0x40);
        let head = w.pos();
        w.b(b"HEAD").u32(0);
        let base = w.pos();
        let refs = w.pos();
        w.u32(0x0100_0000).u32(0).u32(0x0100_0000).u32(0).u32(0x0100_0000).u32(0);
        let si = w.pos();
        w.put32(refs + 4, (si - base) as u32);
        w.u8(e.codec).u8(0).u8(nch as u8).u8(0).u16(rate as u16).u16(0).u32(0).u32(e.n as u32);
        let start_at = w.pos();
        w.u32(0).u32(nb as u32).u32(bsize as u32).u32(spb as u32).u32(used as u32).u32(last_n as u32).u32(padded as u32).u32(spb as u32).u32(4);
        let tt = w.pos();
        w.put32(refs + 12, (tt - base) as u32);
        w.u8(1).u8(1).u16(0).u32(0x0101_0000).u32((tt + 12 - base) as u32);
        w.u8(0x7f).u8(0x40).zeros(6).u8(track.len() as u8).b(track).pad(4);
        let ct = w.pos();
        w.put32(refs + 20, (ct - base) as u32);
        w.u8(nch as u8).zeros(3);
        let crefs = w.pos();
        w.zeros(8 * nch);
        for c in 0..nch {
            let ci = w.pos();
            w.put32(crefs + 8 * c, 0x0100_0000);
            w.put32(crefs + 8 * c + 4, (ci - base) as u32);
            w.u32(0x0100_0000).u32((ci + 8 - base) as u32);
            dsp_info(&mut w, first_ps(e, c), true);
            w.u16(0);
        }
        w.pad(0x20);
        let hs = w.pos() - head;
        w.put32(head + 4, hs as u32);
        w.put32(0x10, head as u32);
        w.put32(0x14, hs as u32);
        if e.codec == 2 {
            let a = w.pos();
            let t = table(e, nb, false);
            w.b(b"ADPC").u32(0).b(&t).pad(0x20);
            let size = w.pos() - a;
            w.put32(a + 4, size as u32);
            w.put32(0x18, a as u32);
            w.put32(0x1C, size as u32);
        }
        let d = w.pos();
        w.b(b"DATA").u32(0).u32(0x18).pad(0x20);
        let start = w.pos();
        w.put32(start_at, start as u32);
        w.b(&data);
        let size = w.pos() - d;
        w.put32(d + 4, size as u32);
        w.put32(0x20, d as u32);
        w.put32(0x24, size as u32);
        let n = w.pos();
        w.put32(0x08, n as u32);
        w.v
    }

    /// BCSTM ("CSTM") / BFSTM ("FSTM"), its first track `track` (none when empty), the SEEK table in `table_le`.
    fn cstm(magic: &[u8; 4], le: bool, e: &Enc, rate: u32, bsize: usize, track: &[u8], table_le: bool) -> Vec<u8> {
        let spb = spb_of(e.codec, bsize);
        let nch = e.data.len();
        let (data, nb, used, padded, last_n) = blocks(e, bsize, spb);
        let mut w = W::new(le);
        w.b(magic).u16(0xFEFF).u16(0x40).u32(0x0004_0000).u32(0).u16(3).u16(0);
        w.u16(0x4000).u16(0).u32(0).u32(0).u16(0x4001).u16(0).u32(0).u32(0).u16(0x4002).u16(0).u32(0).u32(0).pad(0x40);
        let info = w.pos();
        w.b(b"INFO").u32(0);
        let base = w.pos();
        w.u16(0x4100).u16(0).u32(0x18);
        let tref = w.pos();
        if track.is_empty() { w.u16(0).u16(0).u32(u32::MAX); } else { w.u16(0x0101).u16(0).u32(0); }
        let cref = w.pos();
        w.u16(0x0101).u16(0).u32(0);
        w.u8(e.codec).u8(0).u8(nch as u8).u8(0).u32(rate).u32(0).u32(e.n as u32).u32(nb as u32).u32(bsize as u32).u32(spb as u32);
        w.u32(used as u32).u32(last_n as u32).u32(padded as u32).u32(4).u32(spb as u32).u16(0x1F00).u16(0).u32(0x18);
        if !track.is_empty() {
            let tt = w.pos();
            w.put32(tref + 4, (tt - base) as u32);
            w.u32(1).u16(0x4101).u16(0).u32(12);
            w.u8(0x7f).u8(0x40).u8(0).u8(0).u16(0x0100).u16(0).u32(12);
            w.u32(track.len() as u32).b(track).pad(4);
        }
        let ct = w.pos();
        w.put32(cref + 4, (ct - base) as u32);
        w.u32(nch as u32);
        for c in 0..nch { w.u16(0x4102).u16(0).u32((4 + 8 * nch + 8 * c) as u32); }
        for c in 0..nch { w.u16(0x0300).u16(0).u32((8 * (nch - c) + 0x2E * c) as u32); }
        for c in 0..nch { dsp_info(&mut w, first_ps(e, c), false); w.u16(0); }
        w.pad(0x20);
        let isz = w.pos() - info;
        w.put32(info + 4, isz as u32);
        w.put32(0x18, info as u32);
        w.put32(0x1C, isz as u32);
        let s = w.pos();
        let t = table(e, nb, table_le);
        w.b(b"SEEK").u32(0).b(&t).pad(0x20);
        let ssz = w.pos() - s;
        w.put32(s + 4, ssz as u32);
        w.put32(0x24, s as u32);
        w.put32(0x28, ssz as u32);
        let d = w.pos();
        w.b(b"DATA").u32(0).pad(0x20).b(&data);
        let dsz = w.pos() - d;
        w.put32(d + 4, dsz as u32);
        w.put32(0x30, d as u32);
        w.put32(0x34, dsz as u32);
        let n = w.pos();
        w.put32(0x0C, n as u32);
        w.v
    }

    /// BCWAV ("CWAV") / BFWAV ("FWAV").
    fn cwav(magic: &[u8; 4], le: bool, e: &Enc, rate: u32) -> Vec<u8> {
        let nch = e.data.len();
        let mut w = W::new(le);
        w.b(magic).u16(0xFEFF).u16(0x40).u32(0x0001_0200).u32(0).u16(2).u16(0);
        w.u16(0x7000).u16(0).u32(0).u32(0).u16(0x7001).u16(0).u32(0).u32(0).pad(0x40);
        let info = w.pos();
        w.b(b"INFO").u32(0).u8(e.codec).u8(0).u16(0).u32(rate).u32(0).u32(e.n as u32).u32(0);
        let ct = w.pos();
        w.u32(nch as u32);
        for c in 0..nch { w.u16(0x7100).u16(0).u32((4 + 8 * nch + 0x14 * c) as u32); }
        let mut doff = Vec::new();
        let mut at = 0;
        for d in &e.data { doff.push(at); at = (at + d.len()).next_multiple_of(0x20); }
        for c in 0..nch {
            let adpcm = if e.codec == 2 { (0x14 * (nch - c) + 0x2E * c) as u32 } else { u32::MAX };
            w.u16(0x1F00).u16(0).u32((0x18 + doff[c]) as u32).u16(if e.codec == 2 { 0x0300 } else { 0 }).u16(0).u32(adpcm).u32(0);
        }
        let _ = ct;
        if e.codec == 2 { for c in 0..nch { dsp_info(&mut w, first_ps(e, c), false); w.u16(0); } }
        w.pad(0x20);
        let isz = w.pos() - info;
        w.put32(info + 4, isz as u32);
        w.put32(0x18, info as u32);
        w.put32(0x1C, isz as u32);
        let d = w.pos();
        w.b(b"DATA").u32(0).pad(0x20);
        for (c, x) in e.data.iter().enumerate() { w.v.resize(d + 0x20 + doff[c], 0); w.b(x); }
        let dsz = w.pos() - d;
        w.put32(d + 4, dsz as u32);
        w.put32(0x24, d as u32);
        w.put32(0x28, dsz as u32);
        let n = w.pos();
        w.put32(0x0C, n as u32);
        w.v
    }

    /// BWAV (codec 0 PCM16, 1 DSP).
    fn bwav(e: &Enc, rate: u32) -> Vec<u8> {
        let nch = e.data.len();
        let mut w = W::new(true);
        w.b(b"BWAV").u16(0xFEFF).u16(1).u32(0).u16(0).u16(nch as u16);
        let mut at = (0x10 + 0x4C * nch).next_multiple_of(0x40);
        for c in 0..nch {
            w.u16(if e.codec == 2 { 1 } else { 0 }).u16(c as u16).u32(rate).u32(e.n as u32).u32(e.n as u32);
            for k in COEFS { w.u16(if e.codec == 2 { k as i16 as u16 } else { 0 }); }
            w.u32(at as u32).u32(at as u32).u32(1).u32(u32::MAX).u32(0).u16(first_ps(e, c)).u16(0).u16(0).u16(0);
            at = (at + e.data[c].len()).next_multiple_of(0x40);
        }
        for d in &e.data { w.pad(0x40).b(d); }
        w.v
    }

    /// A standard .dsp header for one channel (channel count and interleave in the spare words when `multi`).
    fn dsp_header(w: &mut W, e: &Enc, c: usize, rate: u32, multi: Option<(u16, u16)>) {
        let nib = (e.n / 14 * 16 + if e.n % 14 > 0 { e.n % 14 + 2 } else { 0 }) as u32;
        w.u32(e.n as u32).u32(nib).u32(rate).u16(0).u16(0).u32(2).u32(nib - 1).u32(2);
        dsp_info(w, first_ps(e, c), true);
        let (ch, blk) = multi.unwrap_or((0, 0));
        w.u16(ch).u16(blk).zeros(0x12);
    }
    fn dsp_mono(e: &Enc, rate: u32) -> Vec<u8> {
        let mut w = W::new(false);
        dsp_header(&mut w, e, 0, rate, None);
        w.b(&e.data[0]);
        w.v
    }
    fn dsp_multi(e: &Enc, rate: u32, blk: u16) -> Vec<u8> {
        let nch = e.data.len();
        let mut w = W::new(false);
        for c in 0..nch { dsp_header(&mut w, e, c, rate, Some((nch as u16, blk))); }
        let bs = blk as usize * 8;
        let total = e.data[0].len();
        for b in 0..total.div_ceil(bs) { for d in &e.data { w.b(&d[b * bs..((b + 1) * bs).min(total)]); } }
        w.v
    }

    /// A 16-bit PCM WAV's channels (NIN_WAV), else a made-up two-channel signal: a sweep, a chord and noise.
    fn source() -> (u32, Vec<Vec<i16>>) {
        if let Ok(p) = std::env::var("NIN_WAV") {
            let b = std::fs::read(p).unwrap();
            let (mut i, mut ch, mut rate) = (12, 0usize, 0u32);
            while i + 8 <= b.len() {
                let size = u32::from_le_bytes(b[i + 4..i + 8].try_into().unwrap()) as usize;
                let body = &b[i + 8..(i + 8 + size).min(b.len())];
                if &b[i..i + 4] == b"fmt " { ch = u16::from_le_bytes([body[2], body[3]]) as usize; rate = u32::from_le_bytes(body[4..8].try_into().unwrap()); }
                if &b[i..i + 4] == b"data" {
                    let s: Vec<i16> = body.chunks_exact(2).map(|x| i16::from_le_bytes([x[0], x[1]])).collect();
                    return (rate, (0..ch).map(|c| s.iter().skip(c).step_by(ch).copied().collect()).collect());
                }
                i += 8 + size + (size & 1);
            }
            panic!("no data chunk");
        }
        let n = 70_001;
        let mut seed = 12345u32;
        let chans = (0..2).map(|c| (0..n).map(|i| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let t = i as f64 / 32000.0;
            let v = 0.4 * (2.0 * std::f64::consts::PI * (200.0 + 3000.0 * t) * t * (1.0 + c as f64 * 0.01)).sin()
                + 0.2 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() + 0.25 * (2.0 * std::f64::consts::PI * 660.0 * t).sin()
                + 0.05 * ((seed >> 16) as f64 / 32768.0 - 1.0);
            (v * 32767.0).clamp(-32768.0, 32767.0) as i16
        }).collect()).collect();
        (32000, chans)
    }

    /// Every synthetic variant: (file name, bytes, expected output).
    fn variants() -> Vec<(String, Vec<u8>, Vec<f32>)> {
        let (rate, src) = source();
        let two: Vec<Vec<i16>> = src.iter().cycle().take(2).cloned().collect();
        // six channels: three stereo tracks (the second and third a little quieter), the first plays
        let six: Vec<Vec<i16>> = (0..6).map(|c| two[c % 2].iter().map(|&s| s / (1 + c as i16 / 2)).collect()).collect();
        let mut v = Vec::new();
        for codec in [2u8, 1, 0] {
            let name = ["pcm8", "pcm16", "dsp"][codec as usize];
            let bsize = 0x2000;
            let e = encode(&two, codec, false, spb_of(codec, bsize));
            v.push((format!("synth_{name}.brstm"), brstm(&e, rate, bsize, &[0, 1]), expect(&e, &[0, 1])));
            let el = encode(&two, codec, true, spb_of(codec, bsize));
            v.push((format!("synth_{name}.bcstm"), cstm(b"CSTM", true, &el, rate, bsize, &[0, 1], true), expect(&el, &[0, 1])));
            v.push((format!("synth_{name}_be.bfstm"), cstm(b"FSTM", false, &e, rate, bsize, &[], false), expect(&e, &[0, 1])));
            v.push((format!("synth_{name}_le.bfstm"), cstm(b"FSTM", true, &el, rate, bsize, &[0, 1], true), expect(&el, &[0, 1])));
            v.push((format!("synth_{name}.bcwav"), cwav(b"CWAV", true, &el, rate), expect(&el, &[0, 1])));
            v.push((format!("synth_{name}_be.bfwav"), cwav(b"FWAV", false, &e, rate), expect(&e, &[0, 1])));
            if codec != 0 { v.push((format!("synth_{name}.bwav"), bwav(&el, rate), expect(&el, &[0, 1]))); }
        }
        let e = encode(&six, 2, false, 14336);
        v.push(("synth_dsp_6ch_3tracks.brstm".into(), brstm(&e, rate, 0x2000, &[0, 1]), expect(&e, &[0, 1])));
        v.push(("synth_dsp_6ch_track2.bfstm".into(), cstm(b"FSTM", false, &e, rate, 0x2000, &[2, 3], true), expect(&e, &[2, 3])));
        let m = encode(&two[..1], 2, false, 14336);
        v.push(("synth_mono.dsp".into(), dsp_mono(&m, rate), expect(&m, &[0])));
        let e = encode(&two, 2, false, 14336);
        v.push(("synth_stereo_interleaved.dsp".into(), dsp_multi(&e, rate, 0x1000), expect(&e, &[0, 1])));
        v
    }

    fn decode_all(p: &Path, at: f64, round: i64) -> (Vec<f32>, u64, usize) {
        let (mut s, t) = open_with(p, at, round).unwrap();
        let mut v = Vec::new();
        let mut reads = 0;
        while s.read(&mut v) { reads += 1; assert!(reads < 1 << 24); }
        (v, t, s.h.sel.len())
    }

    fn tmp(name: &str) -> std::path::PathBuf { std::env::temp_dir().join(format!("grovr_nin_{}_{name}", std::process::id())) }

    /// Each synthetic file decodes to exactly what was encoded, probes its length, and seeks land on the same samples.
    #[test]
    fn synthetic_roundtrip_and_seek() {
        for (name, bytes, want) in variants() {
            let p = tmp(&name);
            std::fs::write(&p, &bytes).unwrap();
            let (v, _, ch) = decode_all(&p, 0.0, ROUND);
            assert_eq!(v.len(), want.len(), "{name}: length");
            assert!(v == want, "{name}: samples differ");
            let frames = (want.len() / ch) as u64;
            let rate = open_with(&p, 0.0, ROUND).unwrap().0.h.rate;
            assert_eq!(probe(&p).unwrap().secs, frames as f64 / rate as f64, "{name}: probe");
            // each seek cold (decoding from the start or the table's block) and warm (from the histories kept)
            for t in [1u64, 13, 14, 15, 14335, 14336, 14337, 28672, frames / 2, frames - 1, frames] {
                for warm in [false, true] {
                    if !warm { KNOWN.lock().unwrap().retain(|x| x.0 .0 != p); }
                    let (w, at, _) = decode_all(&p, t as f64 / rate as f64, ROUND);
                    assert_eq!(at, t.min(frames));
                    assert!(w[..] == v[t as usize * ch..], "{name}: seek to {t} (warm {warm})");
                }
            }
            let _ = std::fs::remove_file(&p);
        }
    }

    /// A seek table in the other byte order is still used; a wrong one is set aside (and output stays exact).
    #[test]
    fn seek_table_order_and_garbage() {
        let (rate, src) = source();
        let e = encode(&src, 2, false, 14336);
        let want = expect(&e, &[0, 1]);
        let p = tmp("table.bfstm");
        // a big-endian BFSTM with a little-endian table
        std::fs::write(&p, cstm(b"FSTM", false, &e, rate, 0x2000, &[], true)).unwrap();
        assert!(open_with(&p, 0.0, ROUND).unwrap().0.h.table.as_ref().is_some_and(|t| t.le));
        assert!(decode_all(&p, 0.0, ROUND).0 == want);
        // a table of garbage
        let mut b = cstm(b"FSTM", false, &e, rate, 0x2000, &[], false);
        let s = b.windows(4).position(|x| x == b"SEEK").unwrap();
        for (i, x) in b[s + 8 + 8..s + 8 + 40].iter_mut().enumerate() { *x = (i * 37 + 11) as u8; }
        std::fs::write(&p, &b).unwrap();
        assert!(open_with(&p, 0.0, ROUND).unwrap().0.h.table.is_none());
        let (v, _, _) = decode_all(&p, 0.0, ROUND);
        assert!(v == want);
        let (w, _, _) = decode_all(&p, 30000.0 / rate as f64, ROUND);
        assert!(w[..] == v[60000..]);
        let _ = std::fs::remove_file(&p);
    }

    /// Cut short anywhere, or with bytes of the header changed, nothing panics or hangs; a cut file plays what it holds.
    #[test]
    fn truncated_and_corrupt() {
        for (name, bytes, want) in variants() {
            let p = tmp(&format!("cut_{name}"));
            let step = (bytes.len() / 300).max(1);
            let mut cut = 0;
            while cut < bytes.len() {
                std::fs::write(&p, &bytes[..cut]).unwrap();
                let pr = probe(&p);
                if let Ok((mut s, _)) = open_with(&p, 0.0, ROUND) {
                    let mut v = Vec::new();
                    while s.read(&mut v) {}
                    assert!(want.starts_with(&v), "{name} cut at {cut}");
                    assert_eq!(pr.map(|i| (i.secs * s.h.rate as f64).round() as usize), Some(v.len() / s.h.sel.len()), "{name} cut at {cut}: probe");
                }
                cut += if cut < 0x400 { 1 } else { step };
            }
            let mut seed = 7u32;
            for _ in 0..400 {
                let mut b = bytes.clone();
                for _ in 0..4 {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    let i = (seed >> 8) as usize % 0x200.min(b.len());
                    b[i] = (seed >> 24) as u8;
                }
                std::fs::write(&p, &b).unwrap();
                let _ = probe(&p);
                for at in [0.0, 1.0] {
                    if let Ok((mut s, _)) = open_with(&p, at, ROUND) {
                        let mut v = Vec::new();
                        let mut reads = 0;
                        while s.read(&mut v) { reads += 1; assert!(reads < 100_000); v.clear(); }
                    }
                }
            }
            let _ = std::fs::remove_file(&p);
        }
    }

    /// NIN_SYNTH_DIR=<dir>: writes the synthetic files and, beside each, the output they must decode to (.want.f32).
    #[test]
    fn write_synthetic() {
        let Ok(dir) = std::env::var("NIN_SYNTH_DIR") else { return };
        for (name, bytes, want) in variants() {
            std::fs::write(Path::new(&dir).join(&name), &bytes).unwrap();
            std::fs::write(Path::new(&dir).join(format!("{name}.want.f32")), want.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
        }
    }

    /// NIN_FFCMP="<file>|<ffmpeg s16le raw>|<its channel count>;…": compares with FFmpeg, decoding without the
    /// rounding (as adpcm_thp does) and with it (as shipped). Run with --nocapture.
    #[test]
    fn ffmpeg_compare() {
        for item in std::env::var("NIN_FFCMP").unwrap_or_default().split(';').filter(|x| !x.is_empty()) {
            let mut it = item.split('|');
            let (file, raw, fch) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap().parse::<usize>().unwrap());
            let ff: Vec<i16> = std::fs::read(raw).unwrap().chunks_exact(2).map(|x| i16::from_le_bytes([x[0], x[1]])).collect();
            let (s0, _) = open_with(Path::new(file), 0.0, ROUND).unwrap();
            let h = &s0.h;
            let sel = h.sel.clone();
            println!("{file}: seek table {}", match &h.table { Some(t) => if t.le { "used (little-endian)" } else { "used (big-endian)" }, None => "not used" });
            let ff_frames = ff.len() / fch;
            for round in [0, ROUND] {
                let (v, _, ch) = decode_all(Path::new(file), 0.0, round);
                let frames = v.len() / ch;
                let (mut diff, mut maxd) = (0usize, 0i32);
                for i in 0..frames.min(ff_frames) {
                    for (k, &c) in sel.iter().enumerate() {
                        let d = ((v[i * ch + k] * 32768.0) as i32 - ff[i * fch + c] as i32).abs();
                        if d != 0 { diff += 1; maxd = maxd.max(d); }
                    }
                }
                println!("{file} round {round}: grovr {frames} frames {ch} ch (stored {:?}), ffmpeg {ff_frames} frames {fch} ch; differing samples {diff}, max |diff| {maxd}", sel);
            }
        }
    }

    /// NIN_BENCH=<file>: decode speed, and the time to open at the middle and at the end.
    #[test]
    fn bench() {
        let Ok(p) = std::env::var("NIN_BENCH") else { return };
        let p = Path::new(&p);
        let t = std::time::Instant::now();
        let mut n = 0;
        for _ in 0..20 { let (v, _, ch) = decode_all(p, 0.0, ROUND); n = v.len() / ch; }
        let el = t.elapsed().as_secs_f64() / 20.0;
        let rate = open_with(p, 0.0, ROUND).unwrap().0.h.rate as f64;
        println!("{}: {n} frames in {:.2} ms = {:.0}x realtime", p.display(), el * 1e3, n as f64 / rate / el);
        for at in [n as f64 / rate / 2.0, n as f64 / rate - 0.01] {
            for warm in [false, true] {
                if !warm { KNOWN.lock().unwrap().clear(); }
                let t = std::time::Instant::now();
                let (mut s, _) = open_with(p, at, ROUND).unwrap();
                let mut v = Vec::new();
                s.read(&mut v);
                println!("  open at {at:.2} s + first read ({}): {:.2} ms", if warm { "warm" } else { "cold" }, t.elapsed().as_secs_f64() * 1e3);
            }
        }
    }
}
