#![allow(dead_code)] // decoder state kept for debugging and future packet-loss concealment
//! The Opus packet layer (RFC 6716 §3, §4.5; libopus opus_decoder.c / opus_multistream_decoder.c): the TOC byte and
//! frame packing, SILK / CELT / hybrid frames, the mode transitions (redundant CELT frames, cross-fades, the CELT
//! fade-out after hybrid), and multistream packets (RFC 7845 §5.1.1) with the header's output gain.
use super::celt::CeltDecoder;
use super::rc::RangeDecoder;
use super::silk::{SilkCtl, SilkDecoder};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode { None, Silk, Hybrid, Celt }

const NB: u8 = 1;
const MB: u8 = 2;
const WB: u8 = 3;
const SWB: u8 = 4;
const FB: u8 = 5;

const F20: usize = 960;
const F10: usize = 480;
const F5: usize = 240;
const F2_5: usize = 120;
/// The longest packet: 120 ms.
pub const MAX_FRAME: usize = 5760;

/// Samples per frame (at 48 kHz) of a TOC byte.
pub fn frame_samples(toc: u8) -> usize {
    if toc & 0x80 != 0 { 120 << ((toc >> 3) & 3) }
    else if toc & 0x60 == 0x60 { if toc & 0x08 != 0 { 960 } else { 480 } }
    else { let a = (toc >> 3) & 3; if a == 3 { 2880 } else { 480 << a } }
}
fn toc_mode(toc: u8) -> Mode {
    if toc & 0x80 != 0 { Mode::Celt } else if toc & 0x60 == 0x60 { Mode::Hybrid } else { Mode::Silk }
}
fn toc_bandwidth(toc: u8) -> u8 {
    if toc & 0x80 != 0 { let b = MB + ((toc >> 5) & 3); if b == MB { NB } else { b } }
    else if toc & 0x60 == 0x60 { if toc & 0x10 != 0 { FB } else { SWB } }
    else { NB + ((toc >> 5) & 3) }
}

fn parse_size(d: &[u8]) -> Option<(usize, usize)> {
    match d.first() {
        None => None,
        Some(&b) if b < 252 => Some((1, b as usize)),
        Some(&b) => d.get(1).map(|&c| (2, 4 * c as usize + b as usize)),
    }
}

/// A parsed packet: its TOC, its frames (ranges into the data) and the bytes it took (for self-delimited ones).
pub struct Parsed { pub toc: u8, pub frames: [(usize, usize); 48], pub count: usize, pub used: usize }

/// opus_packet_parse_impl: the frames of a packet (self-delimited: the framing of Appendix B, as all but the last
/// stream of a multistream packet use). None for a malformed packet.
pub fn parse(data: &[u8], self_delimited: bool) -> Option<Parsed> {
    let mut len = data.len();
    if len == 0 { return None; }
    let toc = data[0];
    let fsz = frame_samples(toc);
    let mut p = 1usize;
    len -= 1;
    let mut size = [0usize; 48];
    let mut last_size = len;
    let mut cbr = false;
    let mut pad = 0usize;
    let count;
    match toc & 3 {
        0 => count = 1,
        1 => {
            count = 2;
            cbr = true;
            if !self_delimited {
                if len & 1 != 0 { return None; }
                last_size = len / 2;
                size[0] = last_size;
            }
        }
        2 => {
            count = 2;
            let (bytes, s) = parse_size(&data[p..])?;
            len -= bytes;
            if s > len { return None; }
            size[0] = s;
            p += bytes;
            last_size = len - s;
        }
        _ => {
            if len < 1 { return None; }
            let ch = data[p];
            p += 1;
            len -= 1;
            count = (ch & 0x3F) as usize;
            if count == 0 || fsz * count > MAX_FRAME { return None; }
            if ch & 0x40 != 0 {
                loop {
                    if len == 0 { return None; }
                    let b = data[p];
                    p += 1;
                    len -= 1;
                    let t = if b == 255 { 254 } else { b as usize };
                    if t > len { return None; }
                    len -= t;
                    pad += t;
                    if b != 255 { break; }
                }
            }
            cbr = ch & 0x80 == 0;
            if !cbr {
                last_size = len;
                for s in size.iter_mut().take(count - 1) {
                    let (bytes, v) = parse_size(&data[p..])?;
                    len -= bytes;
                    if v > len { return None; }
                    *s = v;
                    p += bytes;
                    last_size = last_size.checked_sub(bytes + v)?;
                }
            } else if !self_delimited {
                last_size = len / count;
                if last_size * count != len { return None; }
                for s in size.iter_mut().take(count - 1) { *s = last_size; }
            }
        }
    }
    if self_delimited {
        let (bytes, v) = parse_size(&data[p..])?;
        len -= bytes;
        if v > len { return None; }
        p += bytes;
        size[count - 1] = v;
        if cbr {
            if v * count > len { return None; }
            for s in size.iter_mut().take(count - 1) { *s = v; }
        } else if bytes + v > last_size { return None; }
    } else {
        if last_size > 1275 { return None; }
        size[count - 1] = last_size;
    }
    let mut frames = [(0usize, 0usize); 48];
    let mut at = p;
    for i in 0..count {
        if size[i] > 1275 { return None; }
        frames[i] = (at, size[i]);
        at += size[i];
    }
    if at > data.len() { return None; }
    Some(Parsed { toc, frames, count, used: at + pad })
}

/// The samples of a packet (0 for a malformed one).
pub fn packet_samples(data: &[u8]) -> usize {
    match parse(data, false) { Some(p) => p.count * frame_samples(p.toc), None => 0 }
}

/// The CELT overlap window (the mode's), for the transition cross-fades.
fn window() -> &'static [f32; 120] {
    static W: std::sync::OnceLock<[f32; 120]> = std::sync::OnceLock::new();
    W.get_or_init(|| {
        let mut w = [0f32; 120];
        for (i, x) in w.iter_mut().enumerate() {
            let s = (0.5 * std::f64::consts::PI * (i as f64 + 0.5) / 120.0).sin();
            *x = (0.5 * std::f64::consts::PI * s * s).sin() as f32;
        }
        w
    })
}

/// out = in1 faded out into in2, over 2.5 ms (smooth_fade). `out` may be either input, so it works in place.
fn smooth_fade(in1: &[f32], in2: &[f32], out: &mut [f32], ch: usize) {
    let w = window();
    for c in 0..ch {
        for i in 0..F2_5 {
            let g = w[i] * w[i];
            let k = i * ch + c;
            out[k] = g * in2[k] + (1.0 - g) * in1[k];
        }
    }
}

/// One Opus stream's decoder (OpusDecoder), 1 or 2 output channels at 48 kHz.
pub struct Decoder {
    ch: usize,
    silk: SilkDecoder,
    celt: CeltDecoder,
    // the current packet's
    mode: Mode,
    bandwidth: u8,
    frame_size: usize,
    stream_channels: usize,
    // the last frame's
    prev_mode: Mode,
    prev_redundancy: bool,
    silk_ctl: SilkCtl,
    pcm_silk: Vec<i16>,
    trans: Vec<f32>,
    redundant: Vec<f32>,
}

impl Decoder {
    pub fn new(ch: usize) -> Self {
        let ch = ch.clamp(1, 2);
        Decoder {
            ch, silk: SilkDecoder::new(), celt: CeltDecoder::new(ch),
            mode: Mode::None, bandwidth: 0, frame_size: 0, stream_channels: ch, prev_mode: Mode::None, prev_redundancy: false,
            silk_ctl: SilkCtl { channels_api: ch, channels_internal: ch, internal_rate: 16000, payload_ms: 20 },
            pcm_silk: vec![0; MAX_FRAME * 2], trans: vec![0.0; F5 * 2], redundant: vec![0.0; F5 * 2],
        }
    }

    /// opus_decode_frame: one frame (data None: concealment) into `pcm` (interleaved, at most `frame_size`
    /// samples per channel); the samples per channel made.
    fn frame(&mut self, data: Option<&[u8]>, pcm: &mut [f32], frame_size: usize) -> Result<usize, ()> {
        let ch = self.ch;
        let mut frame_size = frame_size.min(MAX_FRAME);
        let data = match data { Some(d) if d.len() > 1 => Some(d), _ => { frame_size = frame_size.min(self.frame_size.max(F2_5)); None } };
        let (mut audiosize, mode, bandwidth);
        if data.is_some() {
            audiosize = self.frame_size;
            mode = self.mode;
            bandwidth = self.bandwidth;
        } else {
            audiosize = frame_size;
            mode = if self.prev_redundancy { Mode::Celt } else { self.prev_mode };
            bandwidth = 0;
            if mode == Mode::None {
                pcm[..audiosize * ch].fill(0.0);
                return Ok(audiosize);
            }
            if audiosize > F20 {
                let mut done = 0;
                while audiosize > 0 {
                    let n = self.frame(None, &mut pcm[done * ch..], audiosize.min(F20))?;
                    if n == 0 { break; }
                    done += n;
                    audiosize = audiosize.saturating_sub(n);
                }
                return Ok(frame_size);
            } else if audiosize < F20 {
                if audiosize > F10 { audiosize = F10; }
                else if mode != Mode::Silk && audiosize > F5 && audiosize < F10 { audiosize = F5; }
            }
        }
        let mut rc = RangeDecoder::new(data.unwrap_or(&[]));
        let mut len = data.map_or(0, |d| d.len());

        let mut transition = data.is_some() && self.prev_mode != Mode::None
            && ((mode == Mode::Celt && self.prev_mode != Mode::Celt && !self.prev_redundancy)
                || (mode != Mode::Celt && self.prev_mode == Mode::Celt));
        let mut trans = std::mem::take(&mut self.trans);
        if transition && mode == Mode::Celt {
            let n = F5.min(audiosize);
            let _ = self.frame(None, &mut trans, n);
        }
        if audiosize > frame_size { self.trans = trans; return Err(()); }
        frame_size = audiosize;

        // SILK
        if mode != Mode::Celt {
            if self.prev_mode == Mode::Celt { self.silk.reset(); }
            self.silk_ctl.payload_ms = (1000 * audiosize / 48000).max(10) as u32;
            if data.is_some() {
                self.silk_ctl.channels_internal = self.stream_channels;
                self.silk_ctl.internal_rate = match (mode, bandwidth) { (Mode::Silk, NB) => 8000, (Mode::Silk, MB) => 12000, _ => 16000 };
            }
            self.silk_ctl.channels_api = ch;
            let lost = data.is_none();
            let mut done = 0usize;
            loop {
                let first = done == 0;
                let out = &mut self.pcm_silk[done * ch..];
                let r = self.silk.decode(if lost { None } else { Some(&mut rc) }, lost, first, &self.silk_ctl, out);
                let n = match r {
                    Ok(n) if n > 0 => n,
                    _ => {
                        if lost {
                            let n = frame_size.saturating_sub(done).max(1);
                            let end = ((done + n) * ch).min(self.pcm_silk.len());
                            self.pcm_silk[done * ch..end].fill(0);
                            n
                        } else { self.trans = trans; return Err(()); }
                    }
                };
                done += n;
                if done >= frame_size { break; }
            }
        }

        let mut redundancy = false;
        let mut celt_to_silk = false;
        let mut redundancy_bytes = 0usize;
        if let (Some(_), true) = (data, mode != Mode::Celt) {
            let extra = if mode == Mode::Hybrid { 20 } else { 0 };
            if rc.tell() + 17 + extra <= 8 * len as i32 {
                redundancy = if mode == Mode::Hybrid { rc.bit_logp(12) } else { true };
                if redundancy {
                    celt_to_silk = rc.bit_logp(1);
                    redundancy_bytes = if mode == Mode::Hybrid { rc.uint(256) as usize + 2 } else { len.saturating_sub(((rc.tell() + 7) >> 3) as usize) };
                    if redundancy_bytes > len || (len - redundancy_bytes) * 8 < rc.tell() as usize {
                        len = 0;
                        redundancy_bytes = 0;
                        redundancy = false;
                    } else {
                        len -= redundancy_bytes;
                    }
                    rc.shrink(redundancy_bytes as u32);
                }
            }
        }
        let start_band = if mode != Mode::Celt { 17 } else { 0 };
        if redundancy { transition = false; }
        if transition && mode != Mode::Celt {
            let n = F5.min(audiosize);
            let _ = self.frame(None, &mut trans, n);
        }
        if bandwidth != 0 {
            self.celt.set_end_band(match bandwidth { NB => 13, MB | WB => 17, SWB => 19, _ => 21 });
        }
        self.celt.set_stream_channels(self.stream_channels);

        let data_all = data.unwrap_or(&[]);
        let red = &mut self.redundant;
        if redundancy && celt_to_silk {
            self.celt.set_start_band(0);
            let _ = self.celt.decode(Some(&data_all[len..len + redundancy_bytes]), None, red, F5, false);
        }
        self.celt.set_start_band(start_band);

        let mut celt_ok = true;
        if mode != Mode::Silk {
            let celt_frame = F20.min(frame_size);
            if mode != self.prev_mode && self.prev_mode != Mode::None && !self.prev_redundancy { self.celt.reset(); }
            let d = data.map(|d| &d[..len]);
            let r = if d.is_some() { self.celt.decode(d, Some(&mut rc), pcm, celt_frame, false) } else { self.celt.decode(None, None, pcm, celt_frame, false) };
            celt_ok = r.is_ok();
        } else {
            pcm[..frame_size * ch].fill(0.0);
            if self.prev_mode == Mode::Hybrid && !(redundancy && celt_to_silk && self.prev_redundancy) {
                self.celt.set_start_band(0);
                let _ = self.celt.decode(Some(&[0xFF, 0xFF]), None, pcm, F2_5, false);
            }
        }
        if mode != Mode::Celt {
            for (p, &s) in pcm[..frame_size * ch].iter_mut().zip(&self.pcm_silk) { *p += (1.0 / 32768.0) * s as f32; }
        }
        if redundancy && !celt_to_silk {
            self.celt.reset();
            self.celt.set_start_band(0);
            let _ = self.celt.decode(Some(&data_all[len..len + redundancy_bytes]), None, red, F5, false);
            if frame_size >= F2_5 {
                let o = ch * (frame_size - F2_5);
                let tail: Vec<f32> = pcm[o..o + F2_5 * ch].to_vec();
                smooth_fade(&tail, &red[ch * F2_5..], &mut pcm[o..], ch);
            }
        }
        if redundancy && celt_to_silk && (self.prev_mode != Mode::Silk || self.prev_redundancy) && frame_size >= F5 {
            pcm[..F2_5 * ch].copy_from_slice(&red[..F2_5 * ch]);
            let cur: Vec<f32> = pcm[ch * F2_5..ch * F5].to_vec();
            smooth_fade(&red[ch * F2_5..], &cur, &mut pcm[ch * F2_5..], ch);
        }
        if transition {
            if audiosize >= F5 {
                pcm[..ch * F2_5].copy_from_slice(&trans[..ch * F2_5]);
                let cur: Vec<f32> = pcm[ch * F2_5..ch * F5].to_vec();
                smooth_fade(&trans[ch * F2_5..], &cur, &mut pcm[ch * F2_5..], ch);
            } else {
                let cur: Vec<f32> = pcm[..ch * F2_5].to_vec();
                smooth_fade(&trans, &cur, pcm, ch);
            }
        }
        self.trans = trans;
        self.prev_mode = mode;
        self.prev_redundancy = redundancy && !celt_to_silk;
        if celt_ok { Ok(audiosize) } else { Err(()) }
    }

    /// opus_decode_native: a whole (non-self-delimited) packet into `pcm`; the samples per channel made.
    /// A malformed packet makes silence of its nominal length (when it has one) and leaves the state alone.
    pub fn packet(&mut self, p: &Parsed, data: &[u8], pcm: &mut [f32]) -> usize {
        let fs = frame_samples(p.toc);
        self.mode = toc_mode(p.toc);
        self.bandwidth = toc_bandwidth(p.toc);
        self.frame_size = fs;
        self.stream_channels = if p.toc & 4 != 0 { 2 } else { 1 };
        let mut n = 0usize;
        for i in 0..p.count {
            let (at, sz) = p.frames[i];
            let out = &mut pcm[n * self.ch..(n + fs) * self.ch];
            match self.frame(Some(&data[at..at + sz]), out, fs) {
                Ok(k) => n += k,
                Err(()) => { out.fill(0.0); n += fs; }
            }
        }
        n
    }

    pub fn reset(&mut self) {
        self.silk.reset();
        self.celt.reset();
        self.prev_mode = Mode::None;
        self.prev_redundancy = false;
        self.frame_size = 0;
        self.mode = Mode::None;
    }
}

/// The multistream decoder of an Ogg Opus / Matroska Opus header: streams, coupled streams and the channel
/// mapping, with the output gain (Q7.8 dB) applied.
pub struct MsDecoder {
    pub channels: usize,
    streams: Vec<Decoder>,
    coupled: usize,
    mapping: Vec<u8>,
    gain: f32,
    buf: Vec<f32>,
    /// mapping family 3: the output channels and the demixing matrix (output × decoded channel, column-major,
    /// already scaled from Q15), and the decoded channels before it
    demix: Option<(usize, Vec<f32>)>,
    pre: Vec<f32>,
}

impl MsDecoder {
    pub fn new(channels: usize, streams: usize, coupled: usize, mapping: &[u8], gain_q8: i16) -> Result<Self, String> {
        if channels == 0 || channels > 255 || streams == 0 || streams > 255 || coupled > streams || streams + coupled > 255 || mapping.len() < channels {
            return Err("bad Opus channel mapping".into());
        }
        if mapping[..channels].iter().any(|&m| m != 255 && m as usize >= streams + coupled) {
            return Err("bad Opus channel mapping".into());
        }
        let streams_v = (0..streams).map(|s| Decoder::new(if s < coupled { 2 } else { 1 })).collect();
        let gain = if gain_q8 != 0 { ((6.48814081e-4f32 * gain_q8 as f32) as f64 * std::f64::consts::LN_2).exp() as f32 } else { 1.0 };
        Ok(MsDecoder { channels, streams: streams_v, coupled, mapping: mapping[..channels].to_vec(), gain, buf: vec![0.0; MAX_FRAME * 2], demix: None, pre: Vec::new() })
    }

    /// The decoder of a family 3 stream (decoded with an identity mapping): its channels go through the demixing
    /// matrix (Q15, `rows` × channels, column-major, as in the OpusHead) into `rows` output channels.
    pub fn demixed(mut self, rows: usize, matrix: &[i16]) -> Self {
        self.demix = Some((rows, matrix.iter().map(|&v| v as f32 * (1.0 / 32768.0)).collect()));
        self
    }

    pub fn reset(&mut self) { for s in &mut self.streams { s.reset(); } }

    /// Decodes one multistream packet, appending its samples (interleaved, in mapping order) to `out`.
    /// The samples per channel appended (0: an unreadable packet that names no length).
    pub fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> usize {
        let Some((rows, m)) = self.demix.take() else { return self.decode_streams(data, out) };
        let mut pre = std::mem::take(&mut self.pre);
        pre.clear();
        let n = self.decode_streams(data, &mut pre);
        // as libopus: each output sample sums its decoded channels' terms in stream order, from 0
        let cols = self.channels;
        let base = out.len();
        out.resize(base + n * rows, 0.0);
        for (f, o) in pre.chunks_exact(cols).zip(out[base..].chunks_exact_mut(rows)) {
            for (j, &x) in f.iter().enumerate() {
                for (r, v) in o.iter_mut().enumerate() { *v += m[j * rows + r] * x; }
            }
        }
        self.pre = pre;
        self.demix = Some((rows, m));
        n
    }

    /// The streams' channels in mapping order (before any demixing).
    fn decode_streams(&mut self, data: &[u8], out: &mut Vec<f32>) -> usize {
        let ns = self.streams.len();
        // the packet's length: the first stream's (all must agree)
        let Some(first) = parse(data, ns > 1) else { return 0 };
        let n = first.count * frame_samples(first.toc);
        if n == 0 || n > MAX_FRAME { return 0; }
        let base = out.len();
        out.resize(base + n * self.channels, 0.0);
        let mut at = 0usize;
        let mut ok = true;
        for s in 0..ns {
            let sc = if s < self.coupled { 2 } else { 1 };
            let rest = &data[at.min(data.len())..];
            let parsed = if ok { parse(rest, s + 1 < ns) } else { None };
            let buf = &mut self.buf[..n * sc];
            match parsed {
                Some(p) if p.count * frame_samples(p.toc) == n => {
                    let got = self.streams[s].packet(&p, rest, buf);
                    if got < n { buf[got * sc..].fill(0.0); }
                    at += p.used;
                }
                _ => { ok = false; buf.fill(0.0); }
            }
            // into the output channels that take this stream's channels
            for (c, &m) in self.mapping.iter().enumerate() {
                let m = m as usize;
                let src = if m == 255 { None }
                    else if m < 2 * self.coupled { if m / 2 == s { Some(m % 2) } else { None } }
                    else if m - self.coupled == s { Some(0) } else { None };
                if let Some(k) = src {
                    for i in 0..n { out[base + i * self.channels + c] = buf[i * sc + k]; }
                }
            }
        }
        if self.gain != 1.0 { for x in &mut out[base..] { *x *= self.gain; } }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn toc_tables() {
        assert_eq!(frame_samples(0x00), 480);
        assert_eq!(frame_samples(0x18), 2880);
        assert_eq!(frame_samples(0x60), 480);
        assert_eq!(frame_samples(0x68), 960);
        assert_eq!(frame_samples(0x80), 120);
        assert_eq!(frame_samples(0xF8), 960);
        assert_eq!(toc_bandwidth(0x80), NB);
        assert_eq!(toc_bandwidth(0xA0), WB);
        assert_eq!(toc_bandwidth(0x70), FB);
    }
    /// Family 3: the demixed output is the matrix times the plain decode (here ½ · a swap of the pair's channels
    /// plus the mono streams), summed as libopus does.
    #[test]
    fn demixing_matrix() {
        let mut x = 0x1357_9BDFu32;
        let mut plain = MsDecoder::new(4, 3, 1, &[0, 1, 2, 3], 0).unwrap();
        // 4 outputs × 4 decoded channels, column-major: out0 = ½·d1, out1 = ½·d0, out2 = ½·d2 − ¼·d3, out3 = ¼·d3
        let m: [i16; 16] = [0, 16384, 0, 0, 16384, 0, 0, 0, 0, 0, 16384, 0, 0, 0, -8192, 8192];
        let mut demix = MsDecoder::new(4, 3, 1, &[0, 1, 2, 3], 0).unwrap().demixed(4, &m);
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for i in 0..400usize {
            let len = 20 + (i * 37) % 300;
            let p: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            a.clear();
            b.clear();
            let n = plain.decode(&p, &mut a);
            assert_eq!(demix.decode(&p, &mut b), n);
            assert_eq!(b.len(), a.len());
            for (d, o) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
                assert_eq!(o, [0.5 * d[1], 0.5 * d[0], 0.5 * d[2] - 0.25 * d[3], 0.25 * d[3]]);
            }
        }
    }
    #[test]
    fn garbage_packets_dont_panic() {
        let mut x = 0x2545_F491u32;
        let mut d = MsDecoder::new(2, 1, 1, &[0, 1], 0).unwrap();
        let mut d6 = MsDecoder::new(6, 4, 2, &[0, 4, 1, 2, 3, 5], -256).unwrap();
        let mut out = Vec::new();
        for i in 0..3000usize {
            let len = (i * 7919) % 400;
            let p: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            out.clear();
            d.decode(&p, &mut out);
            d6.decode(&p, &mut out);
            assert!(out.iter().all(|v| v.is_finite()));
        }
    }
}
