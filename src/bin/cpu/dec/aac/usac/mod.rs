//! xHE-AAC / USAC (MPEG-D Unified Speech and Audio Coding, ISO/IEC 23003-3; audio object type 42) in MP4.
//! The decoder runs a UsacConfig's elements frame by frame: single channels, channel pairs (M/S or complex
//! stereo prediction), LFEs, and extension elements (audio pre-roll, fill; DRC and others skipped). The core is
//! the frequency-domain coder with arithmetic-coded spectra, TNS and noise filling (fd), for 1024- and 768-line
//! frames; SBR (sbr.rs, USAC syntax, 2:1) doubles the rate where configured. MP4 output is gapless (edit list).
//! Seeking starts at an independent frame (usacIndependencyFlag) a few frames before the target, as USAC's
//! random access does, and drops what comes before the target.
//!
//! The LPD core (ACELP / TCX, lpd.rs) decodes speech-like frames and the transitions between it and FD.
//!
//! Not decoded: MPEG Surround 2-1-2 (its mono downmix plays on both channels), SBR's 8:3 and 4:1 ratios, PVC, the harmonic
//! transposer (plain patching instead), inter-TES shaping and pre-flattening, time-warped MDCT, and DRC /
//! loudness normalisation (the output is the plain decode, as with DRC off).
//!
//! Parts: config (UsacConfig), arith (spectral arithmetic decoder, arith_tables), fd (the core coder, stereo,
//! TNS, filterbank), lpd (ACELP, TCX, LPC, FAC, bass postfilter; lpd_tables).
use super::super::{Info, Stream};
use super::bits::Bits;
use super::{mp4, read_unit, track_asc, Unit};
use super::config as aac_config;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

mod arith;
mod arith_tables;
pub mod config;
mod fd;
mod lpd;
mod lpd_tables;

use config::{Config, CPE, EXT, LFE, SCE};
use fd::{Bank, Chan, Stereo};
use super::sbr::Sbr;

const CHUNK: usize = 16384;

/// Whether an AudioSpecificConfig is USAC's (object type 42) with a config this decoder takes.
pub fn sniff_asc(asc: &[u8]) -> bool { matches!(config::from_asc(asc), Some(Ok(_))) }

struct Elem {
    kind: u8,
    ch: Vec<Chan>,
    stereo: Option<Stereo>,
    /// a fragmented extension payload being collected
    frag: Vec<u8>,
    sbr: Option<Box<Sbr>>,
    /// the element's output (after SBR)
    out: [Vec<f32>; 2],
}

/// The decoder of one USAC stream.
pub struct Decoder {
    cfg: Config,
    elems: Vec<Elem>,
    bank: Bank,
    /// output channel → (element, channel), in WAV order
    order: Vec<(usize, usize)>,
    /// after a broken frame: silence until the next independent frame
    broken: bool,
    /// the absolute index of the frame being decoded (SBR's noise phase after a seek)
    frame_index: u64,
}

/// bsOutputChannelPos (Table 74 of 23003-3 / ISO/IEC 23001-8) → WAV speaker bit (100+ for the others).
fn pos_bit(p: u8) -> u32 {
    use aac_config::*;
    match p {
        0 => FL, 1 => FR, 2 => FC, 3 => LF, 4 => SL, 5 => SR, 6 => FLC, 7 => FRC, 8 => BL, 9 => BR, 10 => BC,
        17 => TFL, 18 => TFR, 19 => 13, 20 => 15, 21 => 17, 22 => 16, 25 => 11,
        _ => 100 + p as u32,
    }
}

/// Speaker positions of a channelConfigurationIndex's channels, in element order.
fn config_positions(cfg: u8) -> Option<Vec<u32>> {
    use aac_config::*;
    Some(match cfg {
        1 => vec![FC],
        2 => vec![FL, FR],
        3 => vec![FC, FL, FR],
        4 => vec![FC, FL, FR, BC],
        5 => vec![FC, FL, FR, BL, BR],
        6 => vec![FC, FL, FR, BL, BR, LF],
        7 | 12 => vec![FC, FL, FR, SL, SR, BL, BR, LF],
        8 => vec![FL, FR],
        9 => vec![FL, FR, BC],
        10 => vec![FL, FR, BL, BR],
        11 => vec![FC, FL, FR, BL, BR, BC, LF],
        14 => vec![FC, FL, FR, BL, BR, LF, TFL, TFR],
        _ => return None,
    })
}

impl Decoder {
    pub fn new(cfg: Config) -> Decoder {
        let n = cfg.ccfl;
        let mut elems = Vec::new();
        let mut chans: Vec<(usize, usize)> = Vec::new();
        for (i, e) in cfg.elems.iter().enumerate() {
            let nch = match e.kind { CPE => 2, SCE | LFE => 1, _ => 0 };
            let ch: Vec<Chan> = (0..nch).map(|c| Chan::new(n, if c == 0 { 0x3039 } else { 0x10932 })).collect();
            for c in 0..nch { chans.push((i, c)); }
            // SBR runs on two channels in a plain pair (and MPS with a stereo core), else on one
            let sbr = e.sbr.map(|_| Box::new(Sbr::new(cfg.rate, false, e.kind == CPE && matches!(e.stereo_config, 0 | 3), false, false)));
            let fl = cfg.frame_len().max(2 * n);
            elems.push(Elem { kind: e.kind, ch, stereo: if e.kind == CPE { Some(Stereo::new(n)) } else { None }, frag: Vec::new(), sbr, out: [vec![0.0; fl], vec![0.0; fl]] });
        }
        let pos: Vec<u32> = if cfg.chan_config == 0 {
            (0..chans.len()).map(|i| cfg.out_pos.get(i).map_or(200 + i as u32, |&p| pos_bit(p))).collect()
        } else {
            let p = config_positions(cfg.chan_config).unwrap_or_default();
            (0..chans.len()).map(|i| p.get(i).copied().unwrap_or(200 + i as u32)).collect()
        };
        let mut idx: Vec<usize> = (0..chans.len()).collect();
        // a position named twice keeps the element order
        idx.sort_by_key(|&i| (pos[i], i));
        let order = idx.iter().map(|&i| chans[i]).collect();
        Decoder { bank: Bank::new(n), cfg, elems, order, broken: false, frame_index: 0 }
    }

    pub fn channels(&self) -> usize { self.order.len() }

    /// Continues at another frame of the stream (after a seek): SBR's noise phase follows the position.
    pub fn jump(&mut self, frame: u64) {
        self.frame_index = frame;
        for e in self.elems.iter_mut() { if let Some(s) = e.sbr.as_mut() { s.fresh(); } }
    }
    pub fn frame_len(&self) -> usize { self.cfg.frame_len() }

    /// Decodes one access unit into `out` (interleaved, ±1.0, frame_len × channels). A broken frame comes out as
    /// silence; so do the frames after it until an independent one.
    pub fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) {
        let len = self.frame_len();
        let nch = self.order.len();
        let base = out.len();
        out.resize(base + len * nch, 0.0);
        let mut b = Bits::new(data);
        let indep = b.bit();
        self.frame_index += 1;
        if self.broken && !indep { return; }
        if self.frame(&mut b, indep).is_err() {
            self.broken = true;
            for e in self.elems.iter_mut() {
                for c in e.ch.iter_mut() { c.silence(); }
                for o in e.out.iter_mut() { o.fill(0.0); }
                if let Some(s) = e.stereo.as_mut() { s.prev_ok = false; }
            }
            return;
        }
        self.broken = false;
        // a corrupt frame can overflow the filters: such an element restarts from silence
        let rate = self.cfg.rate;
        for e in self.elems.iter_mut() {
            if e.out.iter().any(|o| o[..len].iter().any(|v| !v.is_finite())) {
                for c in e.ch.iter_mut() { c.silence(); }
                for o in e.out.iter_mut() { o.fill(0.0); }
                if let Some(s) = e.sbr.as_mut() { **s = Sbr::new(rate, false, s.channels() == 2, false, false); }
            }
        }
        let o = &mut out[base..];
        const SCALE: f32 = 1.0 / 32768.0;
        for (c, &(ei, ch)) in self.order.iter().enumerate() {
            let src = &self.elems[ei].out[ch];
            for i in 0..len { o[i * nch + c] = src[i] * SCALE; }
        }
    }

    fn frame(&mut self, b: &mut Bits, indep: bool) -> Result<(), fd::Bad> {
        for i in 0..self.elems.len() {
            let stop = match self.elems[i].kind {
                SCE | LFE => { self.single(b, i, indep)?; false }
                CPE => self.pair(b, i, indep)?,
                EXT => { self.extension(b, i)?; false }
                _ => return Err(fd::Bad),
            };
            // an encoder may end the frame without the last elements' presence bits (zeros past the end)
            if b.left() < -8 { return Err(fd::Bad); }
            if stop {
                // MPEG Surround data (not decoded) has no length: the elements after it can't be found
                for e in self.elems[i + 1..].iter_mut() { for o in e.out.iter_mut() { o.fill(0.0); } }
                break;
            }
        }
        Ok(())
    }

    /// The core's output of channel c of element i to the element's output, through SBR when configured.
    fn finish(&mut self, i: usize, nch: usize) {
        let n = self.cfg.ccfl;
        let e = &mut self.elems[i];
        for c in 0..nch { e.out[c][..n].copy_from_slice(&e.ch[c].out); }
        if let Some(s) = e.sbr.as_mut() {
            let [o0, o1] = &mut e.out;
            s.apply(o0, o1, self.frame_index.wrapping_sub(1));
        }
    }

    /// SBR data of an element (`nch` SBR channels); false when it can't be read.
    fn sbr_data(&mut self, b: &mut Bits, i: usize, nch: usize, indep: bool) -> bool {
        let Some(sc) = self.cfg.elems[i].sbr else { return true };
        let d = sc.dflt;
        let dflt = [d.start_freq, d.stop_freq, d.freq_scale, d.alter_scale, d.noise_bands, d.limiter_bands, d.limiter_gains, d.interpol_freq as u8, d.smoothing_mode as u8];
        let Some(s) = self.elems[i].sbr.as_mut() else { return false };
        s.decode_usac(b, nch, indep, sc.harmonic, sc.inter_tes, sc.pvc, dflt)
    }

    /// UsacSingleChannelElement / UsacLfeElement.
    fn single(&mut self, b: &mut Bits, i: usize, indep: bool) -> Result<(), fd::Bad> {
        let ec = &self.cfg.elems[i];
        let (sfi, nf, tw, rate) = (self.cfg.sf_index, ec.noise_filling, ec.tw_mdct, self.cfg.core_rate);
        let lfe = self.elems[i].kind == LFE;
        let c = &mut self.elems[i].ch[0];
        if lfe {
            c.fd_stream(b, sfi, false, false, false, false, indep)?;
            if c.seq[0] != fd::ONLY_LONG { return Err(fd::Bad); }
            c.apply_tns();
            c.synth(&mut self.bank);
        } else if b.bit() {
            // core_mode 1: the LPD coder
            c.lpd_frame(b, indep, rate)?;
        } else {
            let tns = b.bit();
            c.tns_on = tns;
            c.fd_stream(b, sfi, nf, false, tw, tns, indep)?;
            c.apply_tns();
            c.synth(&mut self.bank);
        }
        if !lfe && !self.sbr_data(b, i, 1, indep) { return Err(fd::Bad); }
        self.finish(i, 1);
        Ok(())
    }

    /// UsacChannelPairElement: the core coder's channels (two, with StereoCoreToolInfo and the stereo tools, or
    /// MPEG Surround's one downmix), SBR, then MPEG Surround 2-1-2 data. MPS isn't decoded: its downmix plays on
    /// both channels, and true is returned (the frame can't be read past it).
    fn pair(&mut self, b: &mut Bits, i: usize, indep: bool) -> Result<bool, fd::Bad> {
        let ec = &self.cfg.elems[i];
        let (sfi, nf, tw, sci, rate) = (self.cfg.sf_index, ec.noise_filling, ec.tw_mdct, ec.stereo_config, self.cfg.core_rate);
        let e = &mut self.elems[i];
        let st = e.stereo.as_mut().unwrap();
        let [c0, c1] = &mut e.ch[..] else { return Err(fd::Bad) };
        if sci == 1 {
            if b.bit() {
                c0.lpd_frame(b, indep, rate)?;
            } else {
                let tns = b.bit();
                c0.tns_on = tns;
                c0.fd_stream(b, sfi, nf, false, tw, tns, indep)?;
                c0.apply_tns();
                c0.synth(&mut self.bank);
            }
        } else {
            let lpd = [b.bit(), b.bit()];
            if lpd[0] || lpd[1] {
                // an LPD channel: no stereo tools, each channel on its own (an FD one with its own TNS flag)
                st.no_common();
                st.prev_ok = false;
                for (c, l) in [(c0, lpd[0]), (c1, lpd[1])] {
                    if l {
                        c.lpd_frame(b, indep, rate)?;
                    } else {
                        let tns = b.bit();
                        c.tns_on = tns;
                        c.fd_stream(b, sfi, nf, false, tw, tns, indep)?;
                        c.apply_tns();
                        c.synth(&mut self.bank);
                    }
                }
                let sbr_ch = if sci == 0 || sci == 3 { 2 } else { 1 };
                if !self.sbr_data(b, i, sbr_ch, indep) { return Err(fd::Bad); }
                self.finish(i, 2);
                if sci == 0 { return Ok(false); }
                if sci != 3 { let [o0, o1] = &mut self.elems[i].out; o1.copy_from_slice(o0); }
                return Ok(true);
            }
            // StereoCoreToolInfo
            let tns_active = b.bit();
            let common_window = b.bit();
            if common_window {
                c0.ics_info(b, sfi)?;
                let mut max1 = c0.max_sfb;
                if !b.bit() { max1 = c0.read_max_sfb(b); }
                c1.copy_window(c0, max1)?;
                let ste = c0.max_sfb.max(c1.max_sfb);
                st.read(b, c0, ste, sci == 0, indep)?;
            } else {
                st.no_common();
            }
            let mut common_tw = false;
            if tw {
                common_tw = b.bit();
                if common_tw && b.bit() { b.skip(16 * 3); }
            }
            let (mut tns0, mut tns1, mut tns_on_lr, mut common_tns) = (false, false, false, false);
            if tns_active {
                if common_window { common_tns = b.bit(); }
                tns_on_lr = b.bit();
                if common_tns {
                    c0.tns_data(b);
                    c1.tns = c0.tns.clone();
                } else if b.bit() {
                    tns0 = true;
                    tns1 = true;
                } else {
                    tns1 = b.bit();
                    tns0 = !tns1;
                }
            }
            c0.tns_on = tns0 || common_tns;
            c1.tns_on = tns1 || common_tns;
            c0.fd_stream(b, sfi, nf, common_window, tw && !common_tw, tns0, indep)?;
            c1.fd_stream(b, sfi, nf, common_window, tw && !common_tw, tns1, indep)?;
            if common_window {
                if !tns_on_lr { c0.apply_tns(); c1.apply_tns(); }
                st.apply(c0, c1);
                if tns_on_lr { c0.apply_tns(); c1.apply_tns(); }
            } else {
                c0.apply_tns();
                c1.apply_tns();
            }
            st.keep(c0, c1);
            c0.synth(&mut self.bank);
            c1.synth(&mut self.bank);
        }
        let sbr_ch = if sci == 0 || sci == 3 { 2 } else { 1 };
        if !self.sbr_data(b, i, sbr_ch, indep) { return Err(fd::Bad); }
        self.finish(i, if sci == 1 { 1 } else { 2 });
        if sci == 0 { return Ok(false); }
        let e = &mut self.elems[i];
        if sci != 3 {
            let [o0, o1] = &mut e.out;
            o1.copy_from_slice(o0);
        }
        Ok(true)
    }

    /// UsacExtElement: collected (fragments joined) and then skipped — audio pre-roll is only needed when
    /// decoding starts at that frame, and seeking here starts earlier instead.
    fn extension(&mut self, b: &mut Bits, i: usize) -> Result<(), fd::Bad> {
        if !b.bit() { return Ok(()); }
        let ec = &self.cfg.elems[i];
        let len = if b.bit() { ec.ext_default_len as usize } else {
            let mut l = b.get(8) as usize;
            if l == 255 { l = l + b.get(16) as usize - 2; }
            l
        };
        if len == 0 { return Ok(()); }
        let (mut start, mut stop) = (true, true);
        if ec.ext_frag { start = b.bit(); stop = b.bit(); }
        if b.left() < 8 * len as isize { return Err(fd::Bad); }
        let e = &mut self.elems[i];
        if start { e.frag.clear(); }
        if !(start && stop) && e.frag.len() < 1 << 20 {
            let at = b.pos();
            e.frag.extend((0..len).map(|_| b.get(8) as u8));
            b.seek(at);
        }
        if stop { e.frag.clear(); }
        b.skip(8 * len);
        Ok(())
    }
}

struct Setup {
    f: File,
    units: Vec<Unit>,
    cfg: Config,
    rate: u32,
    frame_out: u64,
    delay: u64,
    len: u64,
    info: Info,
}

fn setup(path: &Path) -> Result<Setup, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let m = mp4::read(&mut f).ok_or("not an MP4 file")?;
    let t = m.track.ok_or("no audio track")?;
    let asc = track_asc(&t).ok_or("not an AAC track")?;
    let cfg = config::from_asc(&asc).ok_or("not a USAC track")??;
    let units: Vec<Unit> = t.offsets.iter().zip(&t.sizes).map(|(&at, &len)| Unit { at, len, blocks: 1, head: 0, crc: false }).collect();
    if units.is_empty() { return Err("no audio frames".into()); }
    let rate = cfg.rate;
    let frame_out = cfg.frame_len() as u64;
    let total = units.len() as u64 * frame_out;
    let scale = |v: u64, from: u32| if from == 0 { v } else { ((v as u128 * rate as u128 + from as u128 / 2) / from as u128) as u64 };
    let (delay, len) = match (t.edit, m.smpb) {
        (Some((mt, dur)), _) if mt >= 0 => {
            let d = scale(mt as u64, t.timescale);
            let l = if dur > 0 && m.movie_timescale > 0 { scale(dur, m.movie_timescale) } else { total.saturating_sub(d) };
            (d, l)
        }
        (_, Some((pri, pad, orig))) => (pri, if orig > 0 { orig } else { total.saturating_sub(pri + pad) }),
        _ => (0, total),
    };
    let delay = delay.min(total);
    let len = len.min(total - delay);
    let mut info = m.info;
    info.secs = len as f64 / rate as f64;
    Ok(Setup { f, units, cfg, rate, frame_out, delay, len, info })
}

struct Usac {
    f: File,
    units: Vec<Unit>,
    dec: Decoder,
    rate: u32,
    ch: usize,
    next: usize,
    buf: Vec<u8>,
    pcm: Vec<f32>,
    pos: usize,
    have: usize,
    skip: u64,
    left: u64,
}

impl Usac {
    fn unit(&mut self) -> bool {
        let Some(u) = self.units.get(self.next) else { return false };
        self.next += 1;
        self.pcm.clear();
        if !read_unit(&mut self.f, u, &mut self.buf) { return false; }
        self.dec.decode(&self.buf, &mut self.pcm);
        self.pos = 0;
        self.have = self.pcm.len() / self.ch;
        true
    }
}

impl Stream for Usac {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            if self.left == 0 { return false; }
            if self.pos >= self.have {
                if !self.unit() { self.left = 0; return false; }
                continue;
            }
            let avail = (self.have - self.pos) as u64;
            if self.skip > 0 {
                let d = self.skip.min(avail);
                self.skip -= d;
                self.pos += d as usize;
                continue;
            }
            let n = avail.min(CHUNK as u64).min(self.left) as usize;
            out.extend_from_slice(&self.pcm[self.pos * self.ch..(self.pos + n) * self.ch]);
            self.pos += n;
            self.left -= n as u64;
            return true;
        }
    }
}

/// Whether an access unit starts an independent frame (its first bit).
fn independent(f: &mut File, u: &Unit) -> bool {
    let mut b = [0u8; 1];
    u.len > 0 && f.seek(SeekFrom::Start(u.at)).is_ok() && f.read_exact(&mut b).is_ok() && b[0] & 0x80 != 0
}

/// Frames decoded (and dropped) before the wanted one after a seek: the overlap needs one, SBR's envelopes and
/// filterbanks a few more. (An independent frame that continues LPD relies on state from before it, which only
/// its AudioPreRoll would restore: such a seek starts from approximate LPD state.)
fn preroll(cfg: &Config) -> usize { if cfg.sbr() { 8 } else { 2 } }

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut s = setup(path)?;
    let want = if at.is_finite() && at > 0.0 { ((at * s.rate as f64).round() as u64).min(s.len) } else { 0 };
    let abs = want + s.delay;
    let unit = ((abs / s.frame_out) as usize).min(s.units.len().saturating_sub(1));
    // the latest independent frame at least the pre-roll before the target
    let mut start = unit.saturating_sub(preroll(&s.cfg));
    while start > 0 && !independent(&mut s.f, &s.units[start]) { start -= 1; }
    let mut dec = Decoder::new(s.cfg);
    dec.jump(start as u64);
    let ch = dec.channels();
    let first = start as u64 * s.frame_out;
    let u = Usac { f: s.f, units: s.units, dec, rate: s.rate, ch, next: start, buf: Vec::new(), pcm: Vec::new(), pos: 0, have: 0, skip: abs - first, left: s.len - want };
    Ok((Box::new(u), want))
}

pub fn probe(path: &Path) -> Option<Info> { setup(path).ok().map(|s| s.info) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn garbage_frames_dont_panic() {
        let mut x = 0x1234_5678u32;
        let cfgs: [&[u8]; 2] = [
            &[0xf9, 0x46, 0x23, 0x21, 0x10, 0xc0, 0x00],
            &[0xf9, 0x46, 0x43, 0x22, 0x1c, 0xc0, 0x58, 0x52, 0x00, 0x20, 0x00, 0xa0, 0x40, 0x46, 0xd0, 0xb8, 0x00],
        ];
        // and synthetic SBR configs: mono, a pair, MPS from a mono core, 768-line frames
        let mut extra = Vec::new();
        for (kind, sci, idx) in [(SCE, 0u8, 3u8), (CPE, 0, 3), (CPE, 1, 3), (CPE, 0, 0), (CPE, 2, 3)] {
            let mut c = config::from_asc(cfgs[0]).unwrap().unwrap();
            c.sbr_index = idx;
            c.ccfl = if idx == 0 { 768 } else { 1024 };
            c.elems[0].kind = kind;
            c.elems[0].noise_filling = true;
            c.elems[0].stereo_config = sci;
            if idx == 3 {
                let dflt = config::SbrHeader { start_freq: 5, stop_freq: 9, freq_scale: 2, alter_scale: 1, noise_bands: 2, limiter_bands: 2, limiter_gains: 2, interpol_freq: true, smoothing_mode: true };
                c.elems[0].sbr = Some(config::SbrConfig { harmonic: true, inter_tes: true, pvc: false, dflt });
            }
            extra.push(c);
        }
        let all: Vec<Config> = cfgs.iter().map(|a| config::from_asc(a).unwrap().unwrap()).chain(extra).collect();
        for cfg in all {
            let mut ok = 0;
            let mut d = Decoder::new(cfg.clone());
            for len in [0usize, 1, 7, 64, 300, 1000, 6000] {
                for k in 0..200 {
                    let mut v: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
                    // sparse data gets further through the syntax (to SBR and the filterbanks)
                    if k % 2 == 1 { for (i, b) in v.iter_mut().enumerate() { if (i as u32 ^ x) % 8 != 0 { *b = 0; } } }
                    if let Some(b) = v.first_mut() { *b |= 0x80; }
                    let mut out = Vec::new();
                    d.decode(&v, &mut out);
                    assert_eq!(out.len(), d.frame_len() * d.channels());
                    assert!(out.iter().all(|s| s.is_finite()));
                    ok += d.broken as usize ^ 1;
                }
            }
            println!("sbr {} elem {} sci {}: {ok} frames decoded", cfg.sbr_index, cfg.elems[0].kind, cfg.elems[0].stereo_config);
        }
    }

    /// USAC_FILE=<file>: decodes every access unit and lists the ones that fail (run with --nocapture)
    #[test]
    fn file_env() {
        let Ok(p) = std::env::var("USAC_FILE") else { return };
        let mut s = setup(Path::new(&p)).unwrap();
        println!("{:?}", s.cfg);
        let mut d = Decoder::new(s.cfg.clone());
        let mut buf = Vec::new();
        for (i, u) in s.units.iter().enumerate() {
            read_unit(&mut s.f, u, &mut buf);
            let mut b = Bits::new(&buf);
            let indep = b.bit();
            let r = d.frame(&mut b, indep);
            if r.is_err() || i < 2 || i + 2 > s.units.len() { println!("unit {i} len {} indep {indep} ok {} at bit {} of {}", buf.len(), r.is_ok(), b.pos(), buf.len() * 8); }
        }
    }
}
