//! OptimFROG (.ofr): Grovr's own decoder, written from the format as observed (see FORMAT.md in the project
//! notes). A file is a chain of chunks; the audio is in 'COMP' blocks of (by default) ten seconds, each decodable
//! on its own: a range-coded stream that sets up an output stage, a predictor and a residual coder.
//!
//! Covered: integer PCM 8…32 bit (signed and unsigned), mono and stereo, every encoder mode and option of
//! OptimFROG 5.100 (the classic least-squares predictor, the NLMS cascade of the "new" modes and extrafast, all
//! three residual coders, both output stages with affine maps and sparse value sets). Not covered (an error
//! when met): IEEE float files ('OFRX', made by off.exe) and DualStream (.ofs).
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

mod block;
mod lpc;
mod nlms;
mod post;
mod rc;
mod resid;
mod sparse;

use block::{BlockDec, Layout};

pub const EXTS: &[&str] = &["ofr"];

/// Frames handed out per read.
const CHUNK: usize = 4096;

struct Ofr {
    f: File,
    lay: Layout,
    rate: u32,
    ch: usize,
    bits: u16,
    scale: f32,
    /// Total frames (from the header).
    total: u64,
    /// The next frame to hand out.
    at: u64,
    /// The block being decoded and the frame it has reached.
    bi: usize,
    dec: Option<BlockDec>,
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
        let Some(b) = self.lay.blocks.get(bi).copied() else { return };
        let mut p = Vec::with_capacity(b.size as usize);
        if self.f.seek(SeekFrom::Start(b.off)).is_ok() && (&mut self.f).take(b.size as u64).read_to_end(&mut p).is_ok() {
            let whole = p.len() == b.size as usize;
            if let Ok(d) = BlockDec::new(p, whole) { if d.channels() == self.ch { self.dec = Some(d); } }
            // a cut-off last block ends the stream where its bytes end
            if !whole { self.cut = true; }
        }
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
        let got = match self.dec.as_mut() { Some(d) => d.decode(n, &mut self.buf), None => 0 };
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
            out.extend(self.buf.iter().map(|&v| v as f32 * self.scale));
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
    if h.stype > 7 { return Err("IEEE float OptimFROG files are not supported".into()); }
    let ch = h.channels();
    let bits = h.bits();
    let total = h.samples / ch as u64;
    let start = ((at.max(0.0) * h.rate as f64).round() as u64).min(total);
    // the block holding `start`: decoded from its beginning, the frames before `start` dropped
    let bi = lay.blocks.iter().rposition(|b| b.frame <= start).unwrap_or(0);
    let mut s = Ofr {
        f, lay, rate: h.rate, ch, bits: bits as u16, scale: 1.0 / (1u64 << (bits - 1)) as f32, total, at: 0, bi: 0, dec: None, bpos: 0,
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
