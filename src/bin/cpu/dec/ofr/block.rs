//! The file layout (a sequence of tagged chunks: 'OFR ' header, 'HEAD', 'COMP' blocks, 'TAIL', 'MD5 ', tags)
//! and the decoding of one 'COMP' block: the stages are created from the block's 16-bit method word, set up
//! from the start of its range-coded stream (output stage, predictor, residual coder, in that order), and then
//! run in turn.
use super::dual;
use super::lpc;
use super::nlms;
use super::post::Post;
use super::rc::{cvt, Rc};
use super::resid::{Resid, Resid1, Resid3};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// Bits per sample of each sample type (UINT8, SINT8, UINT16, SINT16, UINT24, SINT24, UINT32, SINT32, FLOAT32_0,
/// FLOAT32_16, FLOAT32_24).
pub const TYPE_BITS: [u32; 11] = [8, 8, 16, 16, 24, 24, 32, 32, 32, 32, 32];

#[derive(Clone, Debug)]
pub struct Header {
    /// Total samples (frames × channels).
    pub samples: u64,
    pub stype: u8,
    pub cfg: u8,
    pub rate: u32,
}

impl Header {
    pub fn channels(&self) -> usize { if self.cfg == 0 { 1 } else { 2 } }
    pub fn bits(&self) -> u32 { TYPE_BITS.get(self.stype as usize).copied().unwrap_or(16) }
}

#[derive(Clone, Copy, Debug)]
pub struct BlockRef {
    /// File offset of the chunk's payload (just after 'COMP' and its size).
    pub off: u64,
    pub size: u32,
    /// Samples (frames × channels) in the block.
    pub samples: u32,
    /// First frame of the block.
    pub frame: u64,
    /// Float files: the block's 'DETA' chunk (payload offset, size), the chunk right after it.
    pub deta: Option<(u64, u32)>,
}

pub struct Layout {
    pub head: Header,
    pub blocks: Vec<BlockRef>,
    /// DualStream (.ofs): the blocks use the quantising predictor (kind 4), so the audio is lossy.
    pub lossy: bool,
}

fn u32le(b: &[u8]) -> u32 { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) }

/// Walks the chunks of an OptimFROG file.
pub fn layout(f: &mut File) -> Result<Layout, String> {
    let len = f.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    let mut pos = 0u64;
    let mut hdr = [0u8; 10];
    let rd = |f: &mut File, at: u64, b: &mut [u8]| -> bool { f.seek(SeekFrom::Start(at)).is_ok() && f.read_exact(b).is_ok() };
    if !rd(f, 0, &mut hdr) { return Err("not an OptimFROG file".into()); }
    if &hdr[0..3] == b"ID3" {
        let sz = ((hdr[6] as u64 & 0x7f) << 21) | ((hdr[7] as u64 & 0x7f) << 14) | ((hdr[8] as u64 & 0x7f) << 7) | (hdr[9] as u64 & 0x7f);
        pos = 10 + sz + if hdr[5] & 0x10 != 0 { 10 } else { 0 };
    }
    let mut ch = [0u8; 8];
    if !rd(f, pos, &mut ch) { return Err("not an OptimFROG file".into()); }
    // 'OFRX': an IEEE float file (same header, a float sample type)
    if &ch[0..4] != b"OFR " && &ch[0..4] != b"OFRX" { return Err("not an OptimFROG file".into()); }
    let msize = u32le(&ch[4..8]) as u64;
    if !(15..=1024).contains(&msize) { return Err("bad OptimFROG header".into()); }
    let mut m = vec![0u8; msize as usize];
    if !rd(f, pos + 8, &mut m) { return Err("truncated OptimFROG header".into()); }
    let head = Header {
        samples: u64::from_le_bytes([m[0], m[1], m[2], m[3], m[4], m[5], 0, 0]),
        stype: m[6],
        cfg: m[7],
        rate: u32le(&m[8..12]),
    };
    if head.stype > 10 || head.cfg > 1 || head.rate == 0 { return Err("unsupported OptimFROG sample format".into()); }
    pos += 8 + msize;
    let mut blocks = Vec::new();
    let mut lossy = false;
    let mut frame = 0u64;
    let chn = head.channels() as u64;
    while pos + 8 <= len {
        if !rd(f, pos, &mut ch) { break; }
        let id = [ch[0], ch[1], ch[2], ch[3]];
        if &id == b"APET" || &id[0..3] == b"TAG" { break; }
        if !id.iter().all(|c| c.is_ascii_graphic() || *c == b' ') { break; }
        let size = u32le(&ch[4..8]);
        if &id == b"COMP" {
            let mut b = [0u8; 12];
            if size < 14 || !rd(f, pos + 8, &mut b) { break; }
            let samples = u32le(&b[4..8]);
            if (u16::from_le_bytes([b[10], b[11]]) >> 6) & 0x1f == 4 { lossy = true; }
            blocks.push(BlockRef { off: pos + 8, size, samples, frame, deta: None });
            frame += samples as u64 / chn;
        }
        if &id == b"DETA" { if let Some(b) = blocks.last_mut() { if b.deta.is_none() { b.deta = Some((pos + 8, size)); } } }
        pos += 8 + size as u64;
    }
    Ok(Layout { head, blocks, lossy })
}

/// CRC-32 (IEEE, reflected), as the block checksum.
pub fn crc32(b: &[u8]) -> u32 {
    let mut t = [0u32; 256];
    for (i, e) in t.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 { c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 }; }
        *e = c;
    }
    let mut c = !0u32;
    for &x in b { c = t[((c ^ x as u32) & 0xff) as usize] ^ (c >> 8); }
    !c
}

enum Coder {
    Mean(Resid),
    Energy(Resid1),
    Acm(Resid3),
}

impl Coder {
    fn next(&mut self, rc: &mut Rc, c: usize) -> i32 { match self { Coder::Mean(r) => r.next(rc, c), Coder::Energy(r) => r.next(rc, c), Coder::Acm(r) => r.next(rc, c) } }
    fn err(&self) -> bool { match self { Coder::Mean(r) => r.err, Coder::Energy(r) => r.err, Coder::Acm(r) => r.err } }
}

enum Pred {
    Lpc1(lpc::Mono),
    Lpc2(lpc::Stereo),
    Nlms(nlms::Predictor),
    Cascade(nlms::Plain),
    /// DualStream: the classic predictor over quantised samples.
    Dual1(lpc::Mono, dual::Steps),
    Dual2(lpc::Stereo, dual::Steps),
}

/// One block being decoded.
pub struct BlockDec {
    rc: Rc,
    post: Post,
    pred: Pred,
    resid: Coder,
    ch: usize,
    /// Samples left in the block.
    left: usize,
    shift: u32,
    pub err: bool,
    buf: Vec<i32>,
}

const ORDER: [(usize, usize); 9] = [(12, 4), (24, 8), (36, 12), (48, 16), (64, 20), (96, 32), (128, 40), (192, 64), (256, 80)];
const PERIOD: [u32; 7] = [32, 64, 128, 256, 512, 1024, 2048];

fn lambda(rc: &mut Rc) -> f64 {
    let x = rc.shift(12);
    let x = if x == 0xfff { rc.u16() + 0x1001 } else { x + 2 };
    let x = x as f64;
    (x - 1.0) / x
}

/// The classic predictor's parameters (λ, period, order) and the predictor (Lpc1 or Lpc2).
fn classic(rc: &mut Rc, ch: usize) -> Result<Pred, String> {
    let l = lambda(rc);
    let p = rc.shift(3);
    let period = if p == 7 { rc.u16() + 1 } else { PERIOD[p as usize] };
    let o = rc.shift(5);
    Ok(if ch == 1 {
        let n = if o == 31 { rc.u8() as usize + 1 } else { ORDER.get(o as usize).ok_or("bad predictor order")?.0 };
        Pred::Lpc1(lpc::Mono::new(n, period, l)?)
    } else {
        let (n, c) = if o == 31 { (rc.u8() as usize + 1, rc.u8() as usize) } else { *ORDER.get(o as usize).ok_or("bad predictor order")? };
        Pred::Lpc2(lpc::Stereo::new(n, c, period, l)?)
    })
}

impl BlockDec {
    /// `payload`: the 'COMP' chunk's bytes after its size; `whole`: false for the cut-off last block of a
    /// truncated file (decoded as far as its bytes go, without the checksum).
    pub fn new(payload: Vec<u8>, whole: bool) -> Result<BlockDec, String> {
        if payload.len() < 14 { return Err("short block".into()); }
        if whole && crc32(&payload[4..]) != u32le(&payload[0..4]) { return Err("block checksum mismatch".into()); }
        let samples = u32le(&payload[4..8]) as usize;
        let (stype, cfg) = (payload[8], payload[9]);
        let method = u16::from_le_bytes([payload[10], payload[11]]) as u32;
        if stype > 10 { return Err("unsupported sample type".into()); }
        if cfg > 1 { return Err("unsupported channel layout".into()); }
        let ch = cfg as usize + 1;
        let bits = TYPE_BITS[stype as usize];
        let (pk, kp, kr) = (method & 0x3f, (method >> 6) & 0x1f, (method >> 11) & 0x1f);
        let mut rc = Rc::new(payload[13..].to_vec());
        let mut post = Post::new(&mut rc, pk, ch, bits)?;
        let pbits = post.bits();
        let pred = match kp {
            1 => classic(&mut rc, ch)?,
            2 => Pred::Cascade(nlms::Plain::new(&mut rc, ch, post.rlo, post.rhi)?),
            3 => Pred::Nlms(nlms::Predictor::new(&mut rc, ch, samples, post.rlo, post.rhi)?),
            4 => {
                post.lossy(bits);
                match classic(&mut rc, ch)? {
                    Pred::Lpc1(p) => Pred::Dual1(p, dual::Steps::new(&mut rc, 1, samples as u32)?),
                    Pred::Lpc2(p) => Pred::Dual2(p, dual::Steps::new(&mut rc, 2, samples as u32 / 2)?),
                    _ => unreachable!(),
                }
            }
            _ => return Err(format!("unsupported predictor {kp}")),
        };
        let resid = match kr {
            1 => Coder::Energy(Resid1::new(&mut rc, pbits)),
            2 => Coder::Mean(Resid::new(&mut rc, pbits)),
            3 => Coder::Acm(Resid3::new(&mut rc, pbits, ch)),
            _ => return Err(format!("unsupported residual coder {kr}")),
        };
        Ok(BlockDec { rc, post, pred, resid, ch, left: samples, shift: 32 - pbits.min(32), err: false, buf: Vec::new() })
    }

    pub fn channels(&self) -> usize { self.ch }

    /// Decodes up to `frames` frames, appending interleaved samples; returns the frames decoded (0 at the end or
    /// after an error).
    pub fn decode(&mut self, frames: usize, out: &mut Vec<i32>) -> usize {
        if self.err { return 0; }
        let n = (frames * self.ch).min(self.left);
        let n = n - n % self.ch;
        if n == 0 { return 0; }
        let mut x = std::mem::take(&mut self.buf);
        x.clear();
        for i in 0..n {
            x.push(self.resid.next(&mut self.rc, i % self.ch));
            if self.rc.over { break; }
        }
        if self.resid.err() { self.err = true; }
        // past the end of a cut-off block: keep the whole frames decoded before
        let n = if self.rc.over { self.err = true; let k = x.len().saturating_sub(self.ch); k - k % self.ch } else { n };
        x.truncate(n);
        if n == 0 { self.buf = x; return 0; }
        let sh = self.shift;
        let ok = match &mut self.pred {
            Pred::Lpc1(p) => {
                let (lo, hi) = (self.post.rlo[0], self.post.rhi[0]);
                let mut ok = true;
                for v in x.iter_mut() {
                    let e = cvt(p.predict());
                    let q = if e <= lo { lo } else if e >= hi { hi } else { e };
                    let s = (q.wrapping_add(*v) << sh) >> sh;
                    *v = s;
                    if s < lo || s > hi { ok = false; break; }
                    p.push(s as f64);
                }
                ok
            }
            Pred::Dual1(p, st) => {
                let mut ok = true;
                for v in x.iter_mut() {
                    let Some(q) = st.next() else { ok = false; break };
                    let s = dual::rebuild(p.predict(), q[0], *v, sh);
                    *v = s;
                    p.push(s as f64);
                }
                ok
            }
            Pred::Dual2(p, st) => {
                let mut ok = true;
                for f in x.chunks_exact_mut(2) {
                    let Some(q) = st.next() else { ok = false; break };
                    for c in 0..2 {
                        let s = dual::rebuild(p.predict(c), q[c], f[c], sh);
                        f[c] = s;
                        p.push(c, s as f64);
                    }
                }
                ok
            }
            Pred::Nlms(p) => p.run(&mut x, self.post.rlo, self.post.rhi, sh),
            Pred::Cascade(p) => p.run(&mut x, self.post.rlo, self.post.rhi, sh),
            Pred::Lpc2(p) => {
                let mut ok = true;
                'o: for f in x.chunks_exact_mut(2) {
                    for c in 0..2 {
                        let (lo, hi) = (self.post.rlo[c], self.post.rhi[c]);
                        let e = cvt(p.predict(c));
                        let q = if e <= lo { lo } else if e >= hi { hi } else { e };
                        let s = (q.wrapping_add(f[c]) << sh) >> sh;
                        f[c] = s;
                        if s < lo || s > hi { ok = false; break 'o; }
                        p.push(c, s as f64);
                    }
                }
                ok
            }
        };
        if !ok || !self.post.apply(&mut x) { self.err = true; self.buf = x; return 0; }
        out.extend_from_slice(&x);
        self.left -= n;
        self.buf = x;
        n / self.ch
    }
}
