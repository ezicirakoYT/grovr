//! OptimFROG (.ofr, .ofs): Grovr's own decoder, written from the format as observed (see FORMAT.md in the project
//! notes). A file is a chain of chunks; the audio is in 'COMP' blocks of (by default) ten seconds, each decodable
//! on its own: a range-coded stream that sets up an output stage, a predictor and a residual coder.
//!
//! Covered: integer PCM 8…32 bit (signed and unsigned), mono and stereo, every encoder mode and option of
//! OptimFROG 5.100 (the classic least-squares predictor, the NLMS cascade of the "new" modes and extrafast, all
//! three residual coders, both output stages with affine maps and sparse value sets), and IEEE float files
//! ('OFRX', made by off.exe: an integer block plus a 'DETA' chunk each, see float.rs) and DualStream (.ofs, the
//! lossy mode made by ofs.exe, see dual.rs; played without its .ofc correction file).
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

mod block;
mod dual;
mod float;
mod lpc;
mod nlms;
mod post;
mod rc;
mod resid;
mod sparse;

use block::{BlockDec, Layout};

pub const EXTS: &[&str] = &["ofr", "ofs"];

/// Frames handed out per read.
const CHUNK: usize = 4096;

struct Ofr {
    f: File,
    lay: Layout,
    rate: u32,
    ch: usize,
    /// The source's bit depth (0 for float and for lossy DualStream).
    bits: u16,
    /// Integer files: 2^-(bits-1); float files: what brings the stored range to ±1.0 (FLOAT32_1, _16, _24).
    scale: f32,
    float: bool,
    /// Total frames (from the header).
    total: u64,
    /// The next frame to hand out.
    at: u64,
    /// The block being decoded and the frame it has reached.
    bi: usize,
    dec: Option<BlockDec>,
    /// Float files: the current block's DETA decoder.
    deta: Option<float::Deta>,
    bpos: u64,
    buf: Vec<i32>,
    /// The current block is the cut-off end of a truncated file.
    cut: bool,
}

impl Ofr {
    /// Starts block `bi` (a damaged block decodes as silence).
    fn start(&mut self, bi: usize) {
        self.bi = bi;
        self.bpos = 0;
        self.dec = None;
        self.deta = None;
        let Some(b) = self.lay.blocks.get(bi).copied() else { return };
        let Some((p, whole)) = self.chunk(b.off, b.size) else { return };
        if let Ok(d) = BlockDec::new(p, whole) { if d.channels() == self.ch { self.dec = Some(d); } }
        // a cut-off last block ends the stream where its bytes end
        if !whole { self.cut = true; }
        if self.float && self.dec.is_some() {
            // the samples need the block's DETA chunk too: a file cut off before or inside it ends there
            let last = bi + 1 == self.lay.blocks.len();
            match b.deta.and_then(|(off, size)| self.chunk(off, size)) {
                Some((q, whole)) => {
                    self.deta = float::Deta::new(&q, whole).ok();
                    if !whole { self.cut = true; }
                }
                None => if last { self.cut = true; },
            }
            if self.deta.is_none() { self.dec = None; }
        }
    }

    /// A chunk's payload (as much of it as the file holds) and whether it is all there.
    fn chunk(&mut self, off: u64, size: u32) -> Option<(Vec<u8>, bool)> {
        let mut p = Vec::with_capacity(size as usize);
        if self.f.seek(SeekFrom::Start(off)).is_err() || (&mut self.f).take(size as u64).read_to_end(&mut p).is_err() { return None; }
        let whole = p.len() == size as usize;
        Some((p, whole))
    }

    /// Frames of block `bi` (as its chunk says).
    fn frames_of(&self, bi: usize) -> u64 { self.lay.blocks.get(bi).map_or(0, |b| b.samples as u64 / self.ch as u64) }

    /// Decodes the next up to `n` frames of the current block into `buf` (silence where it can't), advancing.
    /// 0 when the block is done.
    fn fill(&mut self, n: usize) -> usize {
        let left = self.frames_of(self.bi).saturating_sub(self.bpos) as usize;
        let n = n.min(left);
        if n == 0 { return 0; }
        self.buf.clear();
        let mut got = match self.dec.as_mut() { Some(d) => d.decode(n, &mut self.buf), None => 0 };
        // float files: the integer parts and the DETA data make the samples' bits (up to a damaged sample)
        if got > 0 { if let Some(dt) = self.deta.as_mut() {
            let k = dt.apply(&mut self.buf) / self.ch;
            if k < got { got = k; self.buf.truncate(k * self.ch); self.dec = None; }
        } }
        let got = if got == 0 {
            if self.cut { self.total = self.at; return 0; }
            self.dec = None;
            self.buf.clear();
            self.buf.resize(n * self.ch, 0);
            n
        } else { got };
        self.bpos += got as u64;
        got
    }
}

impl Stream for Ofr {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { self.bits }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            if self.at >= self.total || self.bi >= self.lay.blocks.len() { return false; }
            let want = (CHUNK as u64).min(self.total - self.at) as usize;
            let got = self.fill(want);
            if got == 0 {
                let next = self.bi + 1;
                self.start(next);
                continue;
            }
            if self.float {
                // NaN and infinities (which float files may hold) play as silence
                out.extend(self.buf.iter().map(|&v| { let x = f32::from_bits(v as u32) * self.scale; if x.is_finite() { x } else { 0.0 } }));
            } else {
                out.extend(self.buf.iter().map(|&v| v as f32 * self.scale));
            }
            self.at += got as u64;
            return true;
        }
    }
}

fn load(path: &Path) -> Result<(File, Layout), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let lay = block::layout(&mut f)?;
    Ok((f, lay))
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (f, lay) = load(path)?;
    let h = lay.head.clone();
    let ch = h.channels();
    let bits = h.bits();
    let float = h.stype > 7;
    let lossy = lay.lossy;
    // float sample types 8, 9, 10 (FLOAT32_1, _16, _24) hold samples at ±1, ±2^15, ±2^23
    let scale = match h.stype { 8 => 1.0, 9 => 1.0 / 32768.0, 10 => 1.0 / 8388608.0, _ => 1.0 / (1u64 << (bits - 1)) as f32 };
    let total = h.samples / ch as u64;
    let start = ((at.max(0.0) * h.rate as f64).round() as u64).min(total);
    // the block holding `start`: decoded from its beginning, the frames before `start` dropped
    let bi = lay.blocks.iter().rposition(|b| b.frame <= start).unwrap_or(0);
    let mut s = Ofr {
        f, lay, rate: h.rate, ch, bits: if float || lossy { 0 } else { bits as u16 }, scale, float, total, at: 0, bi: 0, dec: None, deta: None, bpos: 0,
        buf: Vec::new(), cut: false,
    };
    s.start(bi);
    let first = s.lay.blocks.get(bi).map_or(0, |b| b.frame);
    s.at = first;
    let mut skip = start - first.min(start);
    while skip > 0 {
        let got = s.fill(skip.min(1 << 16) as usize);
        if got == 0 { break; }
        skip -= got as u64;
        s.at += got as u64;
    }
    s.at = start;
    Ok((Box::new(s), start))
}

pub fn probe(path: &Path) -> Option<Info> {
    let (_, lay) = load(path).ok()?;
    let h = &lay.head;
    let mut i = Info::default();
    i.secs = (h.samples / h.channels() as u64) as f64 / h.rate as f64;
    if !tags::apev2(path, &mut i) { tags::id3v1(path, &mut i); }
    // an ID3v2 tag may lead the file
    let mut head = [0u8; 3];
    if File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"ID3" { tags::id3v2_at(path, 0, &mut i); }
    Some(i)
}
