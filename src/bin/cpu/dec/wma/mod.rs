//! Windows Media Audio (.wma): every .wma file comes in here. The ASF container is read by the demuxer in
//! wmalossless.rs; the codec id then picks the decoder: WMA Standard v1/v2 (standard.rs) or WMA Pro (pro.rs) here,
//! WMA Lossless handed whole to wmalossless.rs, WMA Voice (a speech codec) to voice.rs.
//!
//! Output timeline: the decoders label what they output with frame indices counted from the stream's start, so
//! every sample has a known place in the full decode. For WMA Standard the first two frames (the MDCT's priming)
//! are not output and the decoder's held-back frame is output at the end; WMA Pro skips its first frame, applies
//! the encoder's trims and holds nothing back. Both as FFmpeg's decoders, so the lengths agree.
//!
//! Seeking: a packet's timestamp tells which frame begins in it: WMA Pro stamps the first frame or subframe that
//! starts in the packet (truncated to the ms), so rounding up to the frame grid gives the frame; WMA Standard
//! encoders stamp that frame or one a block into it (and some count the priming frames, some don't), so there the
//! timestamps only bound it, and the exact frame comes from counting the superframe headers (read, not decoded) of
//! the packets around it until the bounds of all their timestamps agree (or from the start). The index (or a
//! bisection over the timestamps) finds the last packet far enough before the wanted frame; a fresh decoder starts
//! there and the frames before the wanted sample are dropped, among them the first few, whose overlap, exponents
//! and reservoir reached back past the start. WMA Pro's counted frames are checked against the timestamps of the
//! next packets; when anything disagrees the start moves back, and in the end the stream is decoded from its start.
//!
//! The length is exact: WMA Standard's from the superframe headers, WMA Pro's from the last packets decoded the same
//! way (the end of their output).
use super::wmalossless::{self as asf, Asf, AsfReader, TAG_WMA_LOSSLESS, TAG_WMA_PRO, TAG_WMA_V1, TAG_WMA_V2, TAG_WMA_VOICE};
use super::{Info, Stream};
use std::path::Path;

mod bits;
mod pro;
mod standard;
mod tab_pro;
mod tab_std;
mod tab_voice;
mod voice;

/// The same extension WMA Lossless (its own decoder's list) uses: all of WMA comes in here.
pub const EXTS: &[&str] = asf::EXTS;

/// Frames handed out per read, at most.
const CHUNK: usize = 16384;

enum Codec {
    Std(Box<standard::WmaStd>),
    Pro(Box<pro::WmaPro>),
    Voice(Box<voice::WmaVoice>),
}

impl Codec {
    fn new(a: &Asf) -> Result<Codec, String> {
        let au = &a.audio;
        match au.format_tag {
            TAG_WMA_V1 | TAG_WMA_V2 => {
                let v = if au.format_tag == TAG_WMA_V1 { 1 } else { 2 };
                Ok(Codec::Std(Box::new(standard::WmaStd::new(v, au.channels as usize, au.rate, au.byte_rate.saturating_mul(8), au.block_align as usize, &au.extra)?)))
            }
            TAG_WMA_PRO => Ok(Codec::Pro(Box::new(pro::WmaPro::new(au.channels as usize, au.rate, au.block_align as usize, &au.extra)?))),
            TAG_WMA_VOICE => Ok(Codec::Voice(Box::new(voice::WmaVoice::new(au.rate, au.block_align as usize, &au.extra)?))),
            t => Err(format!("unsupported ASF audio codec 0x{t:04X}")),
        }
    }
    fn decode(&mut self, obj: &[u8], out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) {
        match self {
            Codec::Std(d) => d.decode(obj, out, marks),
            Codec::Pro(d) => d.decode(obj, out, marks),
            Codec::Voice(d) => d.decode(obj, out, marks),
        }
    }
    fn flush(&mut self, out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) {
        match self {
            Codec::Std(d) => d.flush(out, marks),
            Codec::Pro(d) => d.flush(out, marks),
            Codec::Voice(d) => d.flush(out, marks),
        }
    }
    fn channels(&self) -> usize {
        match self {
            Codec::Std(d) => d.nch,
            Codec::Pro(d) => d.nch,
            Codec::Voice(_) => 1,
        }
    }
    fn frame_len(&self) -> usize {
        match self {
            Codec::Std(d) => d.frame_len,
            Codec::Pro(d) => d.samples_per_frame,
            Codec::Voice(_) => voice::SUPERFRAME,
        }
    }
    /// A start mid-stream: the first frame starting in the next media object is frame `k`.
    fn start_at(&mut self, k: i64, t: &Timing) {
        match self {
            Codec::Std(d) => d.start_at(k),
            Codec::Pro(d) => {
                d.base = k;
                d.t1 = Some(t.t1);
            }
            Codec::Voice(_) => {}
        }
    }
    /// The counts `known` takes, read before an object is decoded.
    fn counts(&self) -> (i64, u64) {
        match self {
            Codec::Std(d) => (d.idx, 0),
            Codec::Pro(d) => (0, d.frames_decoded),
            Codec::Voice(_) => (0, 0),
        }
    }
    /// The frame the decoder's own counting says begins in the object just decoded (its data `obj`), given the
    /// counts before it.
    fn known(&self, obj: &[u8], before: (i64, u64)) -> i64 {
        match self {
            Codec::Std(_) => before.0,
            Codec::Pro(d) => {
                if d.len_prefix {
                    // frames end where they are: the one begun before this packet ends in it
                    d.base + before.1 as i64 + (d.prev_frame_bits(obj) > 0) as i64
                } else {
                    // frames are decoded when the next packet comes: all the ones begun before the next packet
                    d.base + d.frames_decoded as i64
                }
            }
            Codec::Voice(_) => 0,
        }
    }
    /// The frames before the wanted one to decode first: what reaches back into earlier frames (overlap, reused
    /// exponents, the reservoir) has settled after them.
    fn preroll(&self) -> i64 {
        match self {
            Codec::Std(_) => 3,
            Codec::Pro(_) => 2,
            Codec::Voice(_) => 0,
        }
    }
    /// The frame whose output holds sample `want`.
    fn frame_of(&self, want: i64, t: &Timing) -> i64 {
        let fl = self.frame_len() as i64;
        match self {
            Codec::Std(_) => want.div_euclid(fl) + 2,
            Codec::Pro(_) => (want + t.t1).div_euclid(fl) + 1,
            Codec::Voice(_) => want.div_euclid(fl),
        }
    }
}

/// How a file's packet timestamps map to frames: the frame that begins in a packet is ceil(timestamp / frame
/// length) + c, with c in lo..=hi (one value for WMA Pro; WMA Standard encoders stamp either the first new frame or
/// a block inside it, so two); and the trim of WMA Pro's first output frame.
#[derive(Clone, Copy, Debug)]
struct Timing {
    lo: i64,
    hi: i64,
    t1: i64,
}

/// ceil((pts − preroll) · rate / (1000 · frame length)).
fn rule(a: &Asf, pts: u32, fl: usize) -> i64 {
    let num = (pts as i128 - a.preroll_ms as i128) * a.audio.rate as i128;
    let den = 1000 * fl.max(1) as i128;
    let q = num.div_euclid(den);
    (if num.rem_euclid(den) != 0 { q + 1 } else { q }) as i64
}

/// A decoder over the demuxer, object by object, with the output's positions.
struct Run {
    rd: AsfReader,
    codec: Codec,
    nch: usize,
    eof: bool,
}

/// One media object decoded: its timestamp, and the frame the decoder's counting says begins in it.
struct Step {
    pts: u32,
    known: i64,
}

impl Run {
    fn new(path: &Path, a: &Asf) -> Result<Run, String> {
        let codec = Codec::new(a)?;
        let nch = codec.channels();
        Ok(Run { rd: AsfReader::new(path, a.clone())?, codec, nch, eof: false })
    }

    /// Decodes the next object onto `out` / `marks` (at the end: what the decoder holds back, then None).
    fn step(&mut self, out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) -> Option<Step> {
        if self.eof { return None; }
        match self.rd.next_object() {
            Some(o) => {
                let before = self.codec.counts();
                self.codec.decode(&o.data, out, marks);
                Some(Step { pts: o.pts, known: self.codec.known(&o.data, before) })
            }
            None => {
                self.codec.flush(out, marks);
                self.eof = true;
                None
            }
        }
    }
}

/// The end position of decoded output (the last mark's run).
fn end_of(out_frames: usize, marks: &[(usize, i64)]) -> Option<i64> {
    let mut end = None;
    for (i, m) in marks.iter().enumerate() {
        let len = marks.get(i + 1).map_or(out_frames, |x| x.0).saturating_sub(m.0);
        end = Some(end.unwrap_or(i64::MIN).max(m.1 + len as i64));
    }
    end
}

/// WMA Standard: the frames a media object's superframes start (their headers say, with the reservoir; one each
/// without). No decoding needed.
fn std_count(a: &Asf, obj: &[u8]) -> i64 {
    let ba = a.audio.block_align.max(1) as usize;
    let reservoir = std_reservoir(a);
    obj.chunks_exact(ba).map(|sf| if reservoir { (sf[0] & 15) as i64 } else { 1 }).sum()
}

fn std_reservoir(a: &Asf) -> bool {
    let e = &a.audio.extra;
    let flags = match a.audio.format_tag {
        TAG_WMA_V1 if e.len() >= 4 => u16::from_le_bytes([e[2], e[3]]),
        TAG_WMA_V2 if e.len() >= 6 => u16::from_le_bytes([e[4], e[5]]),
        _ => 0,
    };
    flags & 2 != 0
}

fn is_std(a: &Asf) -> bool { matches!(a.audio.format_tag, TAG_WMA_V1 | TAG_WMA_V2) }

/// The timing measured over the first objects: how their frames (counted from the start) and their timestamps
/// relate. None when it can't be measured.
fn calibrate(path: &Path, a: &Asf) -> Option<Timing> {
    if is_std(a) {
        let fl = Codec::new(a).ok()?.frame_len();
        let mut rd = AsfReader::new(path, a.clone()).ok()?;
        let (mut lo, mut hi) = (i64::MAX, i64::MIN);
        let mut idx = 0i64;
        for _ in 0..96 {
            let Some(o) = rd.next_object() else { break };
            if o.packet > 0 {
                let d = idx - rule(a, o.pts, fl);
                lo = lo.min(d);
                hi = hi.max(d);
            }
            idx += std_count(a, &o.data);
        }
        if lo > hi { return Some(Timing { lo: 0, hi: 0, t1: 0 }); }
        if hi - lo > 1 { return None; }
        return Some(Timing { lo, hi, t1: 0 });
    }
    let mut r = Run::new(path, a).ok()?;
    let fl = r.codec.frame_len();
    let (mut out, mut marks) = (Vec::new(), Vec::new());
    let mut c = None;
    let mut checked = 0;
    for q in 0..16 {
        let Some(s) = r.step(&mut out, &mut marks) else { break };
        out.clear();
        marks.clear();
        if q == 0 { continue; }
        let d = s.known - rule(a, s.pts, fl);
        match c {
            None => c = Some(d),
            Some(c0) if c0 != d => return None,
            _ => {}
        }
        checked += 1;
        if checked >= 6 { break; }
    }
    let t1 = match &r.codec {
        Codec::Pro(d) => d.t1.unwrap_or(0),
        _ => 0,
    };
    let c = c.unwrap_or(0);
    Some(Timing { lo: c, hi: c, t1 })
}

/// The frame packet `n` begins (by its timestamp, the earliest it may be); None for a packet no object starts in.
fn packet_frame(rd: &mut AsfReader, n: u64, fl: usize, t: &Timing) -> Option<i64> {
    let (pts, _) = rd.packet_start(n)?;
    Some(rule(&rd.asf, pts, fl) + t.lo)
}

/// The latest packet before `bound` whose first frame is at or before `target`: the index (or a bisection over the
/// timestamps) gives a first guess, then a short walk settles it.
fn locate(rd: &mut AsfReader, target: i64, bound: u64, fl: usize, t: &Timing) -> Option<u64> {
    let bound = bound.min(rd.asf.packets);
    if bound == 0 { return None; }
    // with a choice of two frames, the later one decides
    let target = target - (t.hi - t.lo);
    let le = |rd: &mut AsfReader, p: u64| packet_frame(rd, p, fl, t).map(|k| k <= target);
    let mut p = if !rd.asf.index.is_empty() && rd.asf.index_ms > 0 {
        let ms = ((target - t.lo).max(0) as u128 * fl as u128 * 1000 / rd.asf.audio.rate.max(1) as u128) as u64;
        let i = ((ms + rd.asf.preroll_ms) / rd.asf.index_ms).min(rd.asf.index.len() as u64 - 1) as usize;
        // one entry back: the index may count from the preroll or not
        (rd.asf.index[i.saturating_sub(1)] as u64).min(bound - 1)
    } else {
        let (mut lo, mut hi) = (0u64, bound);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            let mut v = None;
            for q in mid..(mid + 8).min(hi) {
                if let Some(x) = le(rd, q) {
                    v = Some(x);
                    break;
                }
            }
            if v.unwrap_or(false) { lo = mid } else { hi = mid }
        }
        lo
    };
    // forward while the next packets still begin at or before the target, then back past any that begin later
    for _ in 0..512 {
        if p + 1 >= bound || le(rd, p + 1) == Some(false) { break; }
        p += 1;
    }
    for _ in 0..4096 {
        if le(rd, p) == Some(true) { return Some(p); }
        if p == 0 { return None; }
        p -= 1;
    }
    None
}

/// WMA Standard: the exact frame that begins in the first object starting at or after packet `n`, and the one
/// after the stream's last object (Σ of the superframe counts). Each object's timestamp bounds its frame to
/// lo..=hi past ceil(timestamp); objects from a little before `n` on are read (not decoded) until the bounds agree
/// on one value. Without timing (or if they never agree) everything is counted from the start.
fn std_frames(path: &Path, a: &Asf, t: Option<&Timing>, n: u64, to_end: bool) -> Option<(i64, i64)> {
    let fl = Codec::new(a).ok()?.frame_len();
    let mut rd = AsfReader::new(path, a.clone()).ok()?;
    let mut tries: Vec<(u64, bool)> = Vec::new();
    if t.is_some() { tries.push((n.saturating_sub(24), true)); }
    tries.push((0, false));
    for (p0, bounded) in tries {
        let t = t.copied().unwrap_or(Timing { lo: 0, hi: 0, t1: 0 });
        rd.seek_packet(p0);
        // the anchor's frame b: known (0) at the start, else bounded by the timestamps
        let (mut lo, mut hi) = if p0 == 0 { (0i64, 0i64) } else { (i64::MIN, i64::MAX) };
        let mut d = 0i64;
        let mut at = None;
        let mut seen = 0;
        loop {
            let Some(o) = rd.next_object() else { break };
            if at.is_none() && o.packet >= n { at = Some(d); }
            if bounded && o.packet > 0 {
                let r = rule(a, o.pts, fl);
                lo = lo.max(r + t.lo - d);
                hi = hi.min(r + t.hi - d);
                if lo > hi { break; }
            }
            d += std_count(a, &o.data);
            seen += 1;
            if !to_end && lo == hi && at.is_some() && (seen >= 8 || !bounded) { break; }
            if bounded && seen > 256 && lo != hi { break; }
        }
        if lo == hi {
            if let Some(x) = at { return Some((lo + x, lo + d)); }
            if to_end { return Some((lo + d, lo + d)); }
        }
    }
    None
}

/// Decoded output from a start mid-stream, with each sample's place in the full decode.
struct Started {
    run: Run,
    out: Vec<f32>,
    marks: Vec<(usize, i64)>,
}

/// Starts a fresh decoder at packet `n` (its first object beginning frame `base`, or by its timestamp), decodes
/// until the output passes position `until` (or the end), and (by timestamp) checks the counted frames of the next
/// two objects against their timestamps. None when they disagree.
fn start_at(path: &Path, a: &Asf, t: &Timing, n: u64, until: i64, base: Option<i64>) -> Option<Started> {
    let mut run = Run::new(path, a).ok()?;
    let fl = run.codec.frame_len();
    run.rd.seek_packet(n);
    let (mut out, mut marks) = (Vec::new(), Vec::new());
    let o = run.rd.next_object()?;
    run.codec.start_at(base.unwrap_or(rule(a, o.pts, fl) + t.lo), t);
    run.codec.decode(&o.data, &mut out, &mut marks);
    let mut checks = if base.is_some() { 2 } else { 0 };
    for _ in 0..1 << 22 {
        let reached = end_of(out.len() / run.nch.max(1), &marks).map_or(false, |e| e > until);
        if reached && checks >= 2 { break; }
        match run.step(&mut out, &mut marks) {
            Some(s) => {
                if checks < 2 {
                    if s.known != rule(a, s.pts, fl) + t.lo { return None; }
                    checks += 1;
                }
            }
            None => break,
        }
    }
    Some(Started { run, out, marks })
}

/// WMA Pro: the end of the output (the length), from the last packets decoded with positions. None when the timing
/// can't be trusted there.
fn pro_tail_end(path: &Path, a: &Asf, t: &Timing) -> Option<u64> {
    let mut rd = AsfReader::new(path, a.clone()).ok()?;
    let codec = Codec::new(a).ok()?;
    let fl = codec.frame_len();
    let last = (0..a.packets.min(64)).map(|k| a.packets - 1 - k).find_map(|p| packet_frame(&mut rd, p, fl, t))?;
    let mut bound = a.packets;
    for _ in 0..3 {
        // a few packets back, so the counting can be checked on the ones after
        let n = locate(&mut rd, last - codec.preroll() - 2, bound, fl, t)?.min(a.packets.saturating_sub(4));
        if n == 0 { return None; }
        let Some(mut s) = start_at(path, a, t, n, i64::MAX, None) else {
            bound = n;
            continue;
        };
        while s.run.step(&mut s.out, &mut s.marks).is_some() {}
        return end_of(s.out.len() / s.run.nch.max(1), &s.marks).map(|e| e.max(0) as u64);
    }
    None
}

/// The exact length in frames.
fn exact_frames(path: &Path, a: &Asf, t: Option<&Timing>) -> Result<u64, String> {
    let codec = Codec::new(a)?;
    let fl = codec.frame_len() as i64;
    if is_std(a) {
        // every superframe's frames are output, less the first two, plus the one held back
        let (_, end) = std_frames(path, a, t, a.packets.saturating_sub(48), true).ok_or("unreadable WMA stream")?;
        let k = if std_reservoir(a) { end - 2 } else { end - 1 };
        return Ok((k.max(0) * fl) as u64);
    }
    let header = header_frames(a);
    if let Some(t) = t {
        if let Some(n) = pro_tail_end(path, a, t) {
            // (the counting was checked against the timestamps; the header's duration, which encoders round and pad,
            // is only a sanity bound)
            if n.abs_diff(header) <= a.audio.rate as u64 + 8 * fl as u64 { return Ok(n); }
        }
    }
    // count it all
    let mut r = Run::new(path, a)?;
    let (mut out, mut marks) = (Vec::new(), Vec::new());
    let mut n = 0u64;
    let nch = r.nch.max(1);
    loop {
        let more = r.step(&mut out, &mut marks).is_some();
        for (i, m) in marks.iter().enumerate() {
            let len = (marks.get(i + 1).map_or(out.len() / nch, |x| x.0) - m.0) as i64;
            n += (len - (-m.1).clamp(0, len)) as u64;
        }
        out.clear();
        marks.clear();
        if !more { break; }
    }
    Ok(n)
}

/// WMA Voice: the decoder over the whole stream without making audio (the same parsing, superframe by superframe):
/// the exact length.
fn voice_frames(path: &Path, a: &Asf) -> Result<u64, String> {
    let mut r = Run::new(path, a)?;
    if let Codec::Voice(d) = &mut r.codec {
        d.mode = voice::Mode::Parse;
        d.core_from = i64::MAX;
        d.full_from = i64::MAX;
    }
    let (mut out, mut marks) = (Vec::new(), Vec::new());
    while r.step(&mut out, &mut marks).is_some() {}
    match &r.codec {
        Codec::Voice(d) => Ok(d.pos.max(0) as u64),
        _ => Err("not WMA Voice".into()),
    }
}

/// WMA Voice seeking: the stream is parsed (not synthesized) from its start, which places every superframe exactly;
/// the synthesis starts `voice::PREROLL` samples before the wanted one, so its memories (pitch history, filters,
/// postfilter) have settled by then.
fn voice_open(path: &Path, a: &Asf, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let rate = a.audio.rate;
    let total = voice_frames(path, a)?;
    let want = ((at * rate as f64).round() as u64).min(total);
    let mut run = Run::new(path, a)?;
    if let Codec::Voice(d) = &mut run.codec {
        d.mode = voice::Mode::Parse;
        let (core, post) = voice::preroll(rate);
        d.core_from = want as i64 - core;
        d.full_from = want as i64 - post;
    }
    Ok((Box::new(Wma::new(run, rate, want as i64)), want))
}

/// Frames by the header's play duration less the preroll (ms precision only).
fn header_frames(a: &Asf) -> u64 {
    let d = a.play_100ns.saturating_sub(a.preroll_ms * 10_000);
    ((d as u128 * a.audio.rate as u128 + 5_000_000) / 10_000_000) as u64
}

struct Wma {
    run: Run,
    rate: u32,
    nch: usize,
    /// Decoded samples not yet handed out (from `pos`).
    pending: Vec<f32>,
    pos: usize,
    /// Samples placed before this are dropped (until the first one at or after it is kept).
    floor: Option<i64>,
    done: bool,
    tmp: Vec<f32>,
    marks: Vec<(usize, i64)>,
}

impl Wma {
    fn new(run: Run, rate: u32, floor: i64) -> Wma {
        let nch = run.nch;
        Wma { run, rate, nch, pending: Vec::new(), pos: 0, floor: Some(floor), done: false, tmp: Vec::new(), marks: Vec::new() }
    }

    /// Samples onto `pending`; a corrupt stream's non-finite values become silence.
    fn keep(&mut self, s: &[f32]) {
        self.pending.extend(s.iter().map(|&v| if v.is_finite() { v } else { 0.0 }));
    }

    /// Moves decoded samples (with their marks) to `pending`, dropping the ones before the floor.
    fn take(&mut self, out: &[f32], marks: &[(usize, i64)]) {
        let nch = self.nch.max(1);
        let Some(floor) = self.floor else {
            self.keep(out);
            return;
        };
        let total = out.len() / nch;
        for (i, m) in marks.iter().enumerate() {
            let end = marks.get(i + 1).map_or(total, |x| x.0);
            if m.1 + (end - m.0) as i64 > floor {
                let start = m.0 + (floor - m.1).max(0) as usize;
                self.floor = None;
                self.keep(&out[start * nch..]);
                return;
            }
        }
    }
}

impl Stream for Wma {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.nch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let nch = self.nch.max(1);
        for _ in 0..1 << 22 {
            let have = (self.pending.len() - self.pos) / nch;
            if have >= CHUNK || (self.done && have > 0) {
                let n = have.min(CHUNK);
                out.extend_from_slice(&self.pending[self.pos..self.pos + n * nch]);
                self.pos += n * nch;
                return true;
            }
            if self.done { return false; }
            self.pending.drain(..self.pos);
            self.pos = 0;
            let mut tmp = std::mem::take(&mut self.tmp);
            let mut marks = std::mem::take(&mut self.marks);
            tmp.clear();
            marks.clear();
            if self.run.step(&mut tmp, &mut marks).is_none() { self.done = true; }
            self.take(&tmp, &marks);
            self.tmp = tmp;
            self.marks = marks;
        }
        false
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let a = asf::asf_read(path, false)?;
    if a.audio.format_tag == TAG_WMA_LOSSLESS { return asf::open(path, at); }
    if a.audio.encrypted { return Err("protected (DRM) WMA isn't supported".into()); }
    let rate = a.audio.rate;
    if !(at > 0.0) || rate == 0 { return Ok((Box::new(Wma::new(Run::new(path, &a)?, rate, 0)), 0)); }
    if a.audio.format_tag == TAG_WMA_VOICE { return voice_open(path, &a, at); }
    let tm = calibrate(path, &a);
    let total = exact_frames(path, &a, tm.as_ref())?;
    let want = ((at * rate as f64).round() as u64).min(total);
    let c = Codec::new(&a)?;
    let fl = c.frame_len();
    let t = tm.unwrap_or(Timing { lo: 0, hi: 0, t1: 0 });
    let target = c.frame_of(want as i64, &t) - c.preroll();
    let mut rd = AsfReader::new(path, a.clone())?;
    let mut bound = a.packets;
    for _ in 0..4 {
        if target <= 1 { break; }
        let n = if tm.is_some() { locate(&mut rd, target, bound, fl, &t) } else { None };
        let n = match n {
            Some(n) if n > 0 => n,
            // WMA Standard can always count its way (read, not decoded) to a packet: half way back
            _ if is_std(&a) && bound > 1 => bound / 2,
            _ => break,
        };
        // WMA Standard: the exact frame there, by counting; WMA Pro: by the timestamp, checked as it decodes
        let base = if is_std(&a) {
            match std_frames(path, &a, tm.as_ref(), n, false) {
                Some((k, _)) if k <= target => Some(k),
                _ => {
                    bound = n;
                    continue;
                }
            }
        } else {
            None
        };
        match start_at(path, &a, &t, n, want as i64, base) {
            Some(s) if s.marks.first().map_or(false, |m| m.1 <= want as i64) => {
                let mut w = Wma::new(s.run, rate, want as i64);
                w.done = w.run.eof;
                w.take(&s.out, &s.marks);
                return Ok((Box::new(w), want));
            }
            _ => bound = n,
        }
    }
    // no place to start from: decode from the start and drop what comes before
    Ok((Box::new(Wma::new(Run::new(path, &a)?, rate, want as i64)), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let a = asf::asf_read(path, true).ok()?;
    if a.audio.format_tag == TAG_WMA_LOSSLESS { return asf::probe(path); }
    let mut i = a.info.clone();
    if a.audio.rate == 0 { return Some(i); }
    let frames = if a.audio.encrypted || Codec::new(&a).is_err() {
        header_frames(&a)
    } else if a.audio.format_tag == TAG_WMA_VOICE {
        voice_frames(path, &a).unwrap_or_else(|_| header_frames(&a))
    } else {
        let tm = calibrate(path, &a);
        exact_frames(path, &a, tm.as_ref()).unwrap_or_else(|_| header_frames(&a))
    };
    i.secs = frames as f64 / a.audio.rate as f64;
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asf_with(rate: u32, preroll: u64) -> Asf {
        let mut a = Asf::default();
        a.audio.rate = rate;
        a.preroll_ms = preroll;
        a
    }

    #[test]
    fn timestamp_rule_rounds_up_to_the_frame_grid() {
        let a = asf_with(44100, 3000);
        // a frame start truncated to the ms still maps to that frame; a point inside a frame maps to the next
        assert_eq!(rule(&a, 3000, 2048), 0);
        assert_eq!(rule(&a, 3000 + 46, 2048), 1); // 2048 samples = 46.44 ms
        assert_eq!(rule(&a, 3000 + 47, 2048), 2);
        assert_eq!(rule(&a, 2990, 2048), 0);
        assert_eq!(rule(&a, 3000 + 92, 2048), 2); // 4096 = 92.88 ms
    }

    #[test]
    fn frame_lengths() {
        assert_eq!(standard::frame_len_bits(8000, 2, 0), 9);
        assert_eq!(standard::frame_len_bits(22050, 2, 0), 10);
        assert_eq!(standard::frame_len_bits(32000, 1, 0), 10);
        assert_eq!(standard::frame_len_bits(32000, 2, 0), 11);
        assert_eq!(standard::frame_len_bits(44100, 2, 0), 11);
        assert_eq!(standard::frame_len_bits(96000, 3, 0), 12);
        assert_eq!(standard::frame_len_bits(96000, 3, 2), 13);
        assert_eq!(standard::frame_len_bits(44100, 3, 4), 10);
    }

    fn noise(seed: &mut u32, n: usize) -> Vec<u8> {
        (0..n).map(|_| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 17;
            *seed ^= *seed << 5;
            *seed as u8
        }).collect()
    }

    #[test]
    fn garbage_never_panics_standard() {
        let mut seed = 0x9E37_79B9u32;
        for (v, nch, rate, br, ba, extra) in [
            (2u32, 2usize, 44100u32, 128000u32, 2973usize, vec![0, 0, 0, 0, 0x0f, 0, 0, 0, 0, 0]),
            (2, 1, 22050, 20000, 743, vec![0, 0, 0, 0, 0x07, 0, 0, 0, 0, 0]),
            (1, 2, 32000, 64000, 1024, vec![0, 0, 0x01, 0]),
            (2, 2, 8000, 12000, 600, vec![0, 0, 0, 0, 0x1f, 0, 0, 0, 0, 0]),
        ] {
            let mut d = standard::WmaStd::new(v, nch, rate, br, ba, &extra).unwrap();
            let (mut out, mut marks) = (Vec::new(), Vec::new());
            for _ in 0..200 {
                let obj = noise(&mut seed, ba * 3);
                d.decode(&obj, &mut out, &mut marks);
                out.clear();
            }
            d.flush(&mut out, &mut marks);
        }
    }

    #[test]
    fn garbage_never_panics_voice() {
        let mut seed = 0x0BAD_5EEDu32;
        for (rate, ba, flags) in [(8000u32, 150usize, 0x001a80a7u32), (8000, 300, 0x001a88cf), (16000, 600, 0x005a998d), (22050, 640, 0x0000_7f2f), (11025, 37, 0x1001)] {
            let mut extra = vec![0u8; 46];
            extra[18..22].copy_from_slice(&flags.to_le_bytes());
            // a valid tree: frame types 0..16 on codes 0..16
            let mut tree = 0u64;
            for n in 0..17u64 { tree = (tree << 3) | (n / 3); }
            let tb = (tree << (64 - 51)).to_be_bytes();
            extra[22..30].copy_from_slice(&tb);
            let mut d = voice::WmaVoice::new(rate, ba, &extra).unwrap();
            let (mut out, mut marks) = (Vec::new(), Vec::new());
            for k in 0..300 {
                let obj = noise(&mut seed, ba * (1 + k % 3) + (k % 7));
                d.decode(&obj, &mut out, &mut marks);
                assert!(out.iter().all(|v| v.is_finite()));
                out.clear();
                marks.clear();
            }
            d.flush(&mut out, &mut marks);
        }
    }

    #[test]
    fn garbage_never_panics_pro() {
        let mut seed = 0x1234_5678u32;
        // bits 16/24, channel masks stereo / 5.1 / 7.1, decode flags with and without length prefixes
        for (nch, rate, ba, bits, mask, flags) in [
            (2usize, 44100u32, 8192usize, 16u16, 3u32, 0x00e0u16),
            (6, 48000, 16384, 24, 0x3f, 0x00d0),
            (8, 96000, 12000, 24, 0x63f, 0x0010),
            (1, 16000, 1024, 16, 4, 0x0058),
        ] {
            let mut extra = vec![0u8; 18];
            extra[0..2].copy_from_slice(&bits.to_le_bytes());
            extra[2..6].copy_from_slice(&mask.to_le_bytes());
            extra[14..16].copy_from_slice(&flags.to_le_bytes());
            let mut d = pro::WmaPro::new(nch, rate, ba, &extra).unwrap();
            let (mut out, mut marks) = (Vec::new(), Vec::new());
            for k in 0..200 {
                let mut obj = noise(&mut seed, ba * (1 + k % 2));
                // now and then a plausible packet header (sequence numbers in order)
                obj[0] = ((k as u8) << 4) | (obj[0] & 3);
                d.decode(&obj, &mut out, &mut marks);
                out.clear();
            }
        }
    }
}
