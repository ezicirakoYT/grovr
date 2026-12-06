//! The AAC core (ISO 14496-3 4.4–4.6): raw_data_block parsing (SCE, CPE, LFE, CCE, DSE, PCE, FIL), the
//! individual channel stream (section data, scalefactors, pulses, TNS, spectral Huffman data), and the tools —
//! dequantisation, PNS, M/S, intensity stereo, Main-profile prediction, LTP, TNS — up to the filterbank.
//! SBR (and with it PS) runs per element after the filterbank. Output is per channel in the 16-bit sample scale.
use super::bits::{Bits, Vlc};
use super::config::{self, Asc, Slot, CCE, CPE, LFE, SCE};
use super::filterbank::{Bank, EIGHT_SHORT, LONG_START, ONLY_LONG};
use super::sbr::Sbr;
use super::tables as t;
use std::sync::OnceLock;

struct Books { sf: Vlc, spec: Vec<Vlc>, unpack: Vec<Vec<[i8; 4]>>, pow43: Vec<f32> }

fn books() -> &'static Books {
    static B: OnceLock<Books> = OnceLock::new();
    B.get_or_init(|| {
        let sf_codes: Vec<(u32, u8, i32)> = (0..121).map(|i| (t::SF_CODES[i], t::SF_BITS[i], i as i32)).collect();
        let tabs: [(&[u16], &[u8]); 11] = [
            (&t::CODES1, &t::BITS1), (&t::CODES2, &t::BITS2), (&t::CODES3, &t::BITS3), (&t::CODES4, &t::BITS4),
            (&t::CODES5, &t::BITS5), (&t::CODES6, &t::BITS6), (&t::CODES7, &t::BITS7), (&t::CODES8, &t::BITS8),
            (&t::CODES9, &t::BITS9), (&t::CODES10, &t::BITS10), (&t::CODES11, &t::BITS11),
        ];
        let spec = tabs.iter().map(|(c, l)| Vlc::new(&c.iter().zip(l.iter()).enumerate().map(|(i, (&c, &l))| (c as u32, l, i as i32)).collect::<Vec<_>>(), 8)).collect();
        let unpack = (1..=11).map(|cb: usize| {
            let n = tabs[cb - 1].0.len();
            (0..n).map(|i| {
                let i = i as i32;
                match cb {
                    1 | 2 => [(i / 27 - 1) as i8, ((i / 9) % 3 - 1) as i8, ((i / 3) % 3 - 1) as i8, (i % 3 - 1) as i8],
                    3 | 4 => [(i / 27) as i8, ((i / 9) % 3) as i8, ((i / 3) % 3) as i8, (i % 3) as i8],
                    5 | 6 => [(i / 9 - 4) as i8, (i % 9 - 4) as i8, 0, 0],
                    7 | 8 => [(i / 8) as i8, (i % 8) as i8, 0, 0],
                    9 | 10 => [(i / 13) as i8, (i % 13) as i8, 0, 0],
                    _ => [(i / 17) as i8, (i % 17) as i8, 0, 0],
                }
            }).collect()
        }).collect();
        let pow43 = (0..8192).map(|q: i32| (q as f64).powf(4.0 / 3.0) as f32).collect();
        Books { sf: Vlc::new(&sf_codes, 8), spec, unpack, pow43 }
    })
}

#[derive(Clone, Copy)]
pub struct Pred { r0: f32, r1: f32, cor0: f32, cor1: f32, var0: f32, var1: f32 }
const PRED0: Pred = Pred { r0: 0.0, r1: 0.0, cor0: 0.0, cor1: 0.0, var0: 1.0, var1: 1.0 };

#[inline] fn flt16_round(x: f32) -> f32 { f32::from_bits((x.to_bits().wrapping_add(0x8000)) & 0xFFFF_0000) }
#[inline] fn flt16_even(x: f32) -> f32 { let i = x.to_bits(); f32::from_bits((i.wrapping_add(0x7FFF).wrapping_add((i & 0x10000) >> 16)) & 0xFFFF_0000) }
#[inline] fn flt16_trunc(x: f32) -> f32 { f32::from_bits(x.to_bits() & 0xFFFF_0000) }

fn predict(p: &mut Pred, coef: &mut f32, enable: bool) {
    const A: f32 = 0.953125;
    const ALPHA: f32 = 0.90625;
    let (r0, r1, cor0, cor1, var0, var1) = (p.r0, p.r1, p.cor0, p.cor1, p.var0, p.var1);
    let k1 = if var0 > 1.0 { cor0 * flt16_even(A / var0) } else { 0.0 };
    let k2 = if var1 > 1.0 { cor1 * flt16_even(A / var1) } else { 0.0 };
    let pv = flt16_round(k1 * r0 + k2 * r1);
    if enable { *coef += pv; }
    let e0 = *coef;
    let e1 = e0 - k1 * r0;
    p.cor1 = flt16_trunc(ALPHA * cor1 + r1 * e1);
    p.var1 = flt16_trunc(ALPHA * var1 + 0.5 * (r1 * r1 + e1 * e1));
    p.cor0 = flt16_trunc(ALPHA * cor0 + r0 * e0);
    p.var0 = flt16_trunc(ALPHA * var0 + 0.5 * (r0 * r0 + e0 * e0));
    p.r1 = flt16_trunc(A * (r0 - k1 * e0));
    p.r0 = flt16_trunc(A * e0);
}

#[derive(Clone)]
pub struct Ltp { present: bool, lag: usize, coef: f32, used: [bool; 40] }
impl Default for Ltp { fn default() -> Self { Ltp { present: false, lag: 0, coef: 0.0, used: [false; 40] } } }

#[derive(Clone, Default)]
pub struct Tns { present: bool, n_filt: [u8; 8], length: [[u8; 4]; 8], order: [[u8; 4]; 8], direction: [[bool; 4]; 8], coef: [[[f32; 20]; 4]; 8] }

#[derive(Clone)]
pub struct Ics {
    /// current, previous
    seq: [u8; 2],
    kb: [bool; 2],
    max_sfb: usize,
    num_groups: usize,
    group_len: [usize; 8],
    num_windows: usize,
    swb: &'static [u16],
    num_swb: usize,
    tns_max_bands: usize,
    predictor_present: bool,
    reset_group: usize,
    pred_used: [bool; 41],
    ltp: Ltp,
}

impl Default for Ics {
    fn default() -> Self {
        Ics { seq: [0; 2], kb: [false; 2], max_sfb: 0, num_groups: 1, group_len: [1; 8], num_windows: 1, swb: &[0], num_swb: 0, tns_max_bands: 0, predictor_present: false, reset_group: 0, pred_used: [false; 41], ltp: Ltp::default() }
    }
}

pub struct Chan {
    ics: Ics,
    band_type: [u8; 128],
    sf: [i32; 128],
    coef: Vec<f32>,
    overlap: Vec<f32>,
    /// the frame's output (twice the frame length when SBR runs)
    pub out: Vec<f32>,
    ltp_state: Vec<f32>,
    pred: Vec<Pred>,
    pred_init: bool,
    tns: Tns,
}

impl Chan {
    fn new(n: usize) -> Chan {
        Chan { ics: Ics::default(), band_type: [0; 128], sf: [0; 128], coef: vec![0.0; n], overlap: vec![0.0; n], out: vec![0.0; 2 * n], ltp_state: Vec::new(), pred: Vec::new(), pred_init: false, tns: Tns::default() }
    }
}

pub struct Elem {
    pub kind: u8,
    pub id: u8,
    pub ch: [Chan; 2],
    pub present: bool,
    ms_mask: [bool; 128],
    pub sbr: Option<Box<Sbr>>,
    coup: Coup,
}

/// What a coupling channel element couples into: its point (0 before TNS, 1 between TNS and the filterbank,
/// 3 after it), the targets (element type, id, which channels: 1 left, 2 right... as 14496-3 cc_l / cc_r) and the
/// gains per target channel and band.
#[derive(Default)]
struct Coup { point: u8, targets: Vec<(u8, u8, u8)>, gains: Vec<[f32; 128]> }

#[derive(Debug)]
pub struct Bad;

const ZERO_BT: u8 = 0;
const NOISE_BT: u8 = 13;
const INTENSITY_BT2: u8 = 14;
const INTENSITY_BT: u8 = 15;

/// The decoder of one AAC stream.
pub struct Decoder {
    pub asc: Asc,
    /// frame length of the core: 1024 or 960
    pub n: usize,
    pub sbr: bool,
    pub ps: bool,
    /// downsampled SBR: the output stays at the core's rate
    pub downsampled: bool,
    pub elems: Vec<Elem>,
    /// output channel → (element index, channel) — resolved lazily from `layout`
    pub layout: Vec<Slot>,
    /// output order: indices into the flattened layout channels
    pub order: Vec<(usize, usize)>,
    bank: Bank,
    rand: u32,
    /// the absolute index of the frame being decoded (seeds PNS noise, sets SBR's noise phase)
    pub frame_index: u64,
    /// whether the first frame decoded saw SBR / PS data (implicit signalling)
    pub saw_sbr: bool,
    pub saw_ps: bool,
    /// the element sequence of the first frame (for streams with no layout)
    pub first_elems: Vec<(u8, u8)>,
    /// the first program_config_element seen in the stream
    pub pce_seen: Option<config::Pce>,
    /// a fill element naming libfaac (whose streams start with a frame of priming nothing else signals)
    pub libfaac: bool,
    pred_buf: Vec<f32>,
    pred_freq: Vec<f32>,
}

impl Decoder {
    pub fn new(asc: Asc, sbr: bool, ps: bool) -> Decoder {
        let n = if asc.short_frame { 960 } else { 1024 };
        Decoder {
            downsampled: sbr && asc.sbr == 1 && asc.ext_rate > 0 && asc.ext_rate < 2 * asc.rate, asc, n, sbr, ps, elems: Vec::new(), layout: Vec::new(), order: Vec::new(), bank: Bank::new(n), rand: 0x1f2e3d4c,
            frame_index: 0, saw_sbr: false, saw_ps: false, first_elems: Vec::new(), pce_seen: None, libfaac: false, pred_buf: vec![0.0; 2 * n], pred_freq: vec![0.0; n],
        }
    }

    /// Sets the output layout and its WAV order; returns the channel count.
    pub fn set_layout(&mut self, layout: Vec<Slot>) -> usize {
        let mut chans: Vec<(u32, usize, usize)> = Vec::new();
        for (i, s) in layout.iter().enumerate() {
            chans.push((s.pos[0], i, 0));
            if s.kind == CPE { chans.push((s.pos[1], i, 1)); }
        }
        // mono with parametric stereo: two channels out of the one SCE
        if self.ps && chans.len() == 1 { chans = vec![(config::FL, 0, 0), (config::FR, 0, 1)]; }
        chans.sort_by_key(|c| c.0);
        self.order = chans.iter().map(|c| (c.1, c.2)).collect();
        self.layout = layout;
        self.order.len()
    }

    fn elem(&mut self, kind: u8, id: u8) -> usize {
        if let Some(i) = self.elems.iter().position(|e| e.kind == kind && e.id == id) { return i; }
        let n = self.n;
        let sbr = if self.sbr && kind != CCE { Some(Box::new(Sbr::new(self.asc.rate * 2, self.asc.short_frame, kind == CPE, self.ps && kind == SCE, self.downsampled))) } else { None };
        self.elems.push(Elem { kind, id, ch: [Chan::new(n), Chan::new(n)], present: false, ms_mask: [false; 128], sbr, coup: Coup::default() });
        self.elems.len() - 1
    }

    /// Output samples per channel per frame.
    pub fn frame_len(&self) -> usize { if self.sbr && !self.downsampled { 2 * self.n } else { self.n } }

    /// Decodes one raw_data_block (an access unit) into `out` (interleaved, ±1.0 scale, frame_len × channels).
    /// A broken frame comes out as silence.
    pub fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> usize {
        let len = self.frame_len();
        let nch = self.order.len();
        let base = out.len();
        out.resize(base + len * nch, 0.0);
        // the PNS noise of a frame depends only on where the frame is (so seeking gives the same noise)
        self.rand = 0x1f2e3d4c ^ (self.frame_index as u32).wrapping_mul(0x9E37_79B1) ^ ((self.frame_index >> 32) as u32);
        for e in self.elems.iter_mut() { e.present = false; }
        let (ok, used) = {
            let mut b = Bits::new(data);
            let ok = self.block(&mut b).is_ok();
            b.align();
            (ok, (b.pos() / 8).min(data.len()))
        };
        if ok {
            self.synth();
        }
        self.frame_index += 1;
        if !ok { return data.len(); }
        let o = &mut out[base..];
        for (c, &(li, ch)) in self.order.iter().enumerate() {
            let s = &self.layout[li];
            let Some(e) = self.elems.iter().find(|e| e.kind == s.kind && e.id == s.id && e.present) else { continue };
            // mono + PS: the second channel is the SBR element's right output
            let src = &e.ch[ch].out;
            const SCALE: f32 = 1.0 / 32768.0;
            for i in 0..len { o[i * nch + c] = src[i] * SCALE; }
        }
        used
    }

    /// SBR and PS headers read so far, over all elements.
    pub fn headers(&self) -> (u32, u32) {
        let mut h = (0, 0);
        for e in &self.elems {
            if let Some(s) = e.sbr.as_ref() {
                h.0 += s.headers;
                if let Some(p) = s.ps.as_ref() { h.1 += p.headers; }
            }
        }
        h
    }

    /// Continues at another frame of the stream (after a seek): SBR's noise phase follows the position.
    pub fn jump(&mut self, frame: u64) {
        self.frame_index = frame;
        for e in self.elems.iter_mut() { if let Some(s) = e.sbr.as_mut() { s.fresh(); } }
    }

    fn block(&mut self, b: &mut Bits) -> Result<(), Bad> {
        let start = b.pos();
        let mut prev: Option<usize> = None;
        let mut count = 0;
        let first = self.first_elems.is_empty();
        loop {
            if b.left() < 3 { return Err(Bad); }
            let kind = b.get(3) as u8;
            if kind == 7 { break; }
            let id = b.get(4) as u8;
            count += 1;
            if count > 64 { return Err(Bad); }
            match kind {
                SCE | LFE | CPE | CCE => {
                    if first && kind != CCE { self.first_elems.push((kind, id)); }
                    let i = self.elem(kind, id);
                    if self.elems[i].present { return Err(Bad); }
                    self.elems[i].present = true;
                    match kind {
                        CPE => self.cpe(b, i)?,
                        CCE => self.cce(b, i)?,
                        _ => { let (aot, sf, sh) = (self.asc.aot, self.asc.sf_index, self.asc.short_frame); let mut ch = std::mem::replace(&mut self.elems[i].ch[0], Chan::new(0)); let r = self.ics(b, &mut ch, false, aot, sf, sh); self.elems[i].ch[0] = ch; r?; if aot == 1 { predict_ch(&mut self.elems[i].ch[0], sf); } }
                    }
                    prev = Some(i);
                }
                4 => {
                    // data stream element
                    let align = b.bit();
                    let mut n = b.get(8) as usize;
                    if n == 255 { n += b.get(8) as usize; }
                    if align { b.align(); }
                    b.skip(8 * n);
                }
                5 => match config::read_pce(b, start) {
                    Some(p) => if self.pce_seen.is_none() { self.pce_seen = Some(p) },
                    None => return Err(Bad),
                },
                6 => {
                    let mut n = id as isize;
                    if n == 15 { n += b.get(8) as isize - 1; }
                    if b.left() < 8 * n { return Err(Bad); }
                    while n > 0 {
                        let used = self.extension(b, n as usize, prev);
                        n -= used as isize;
                    }
                }
                _ => return Err(Bad),
            }
            if b.over() { return Err(Bad); }
        }
        Ok(())
    }

    /// One extension_payload of `cnt` bytes; returns the bytes it used.
    fn extension(&mut self, b: &mut Bits, cnt: usize, prev: Option<usize>) -> usize {
        let start = b.pos();
        let kind = b.get(4);
        match kind {
            13 | 14 => {
                if let Some(i) = prev {
                    self.saw_sbr = true;
                    let el = self.elems[i].kind;
                    if let Some(s) = self.elems[i].sbr.as_mut() {
                        s.decode_extension(b, kind == 14, el, self.frame_index);
                        if s.saw_ps { self.saw_ps = true; }
                    }
                }
                b.seek(start + cnt * 8);
                cnt
            }
            11 => {
                // dynamic range control: parsed for its length only
                let mut n = 1;
                if b.bit() { b.skip(8); n += 1; }
                if b.bit() {
                    let mut chans = 0;
                    loop { b.skip(7); chans += 7; n += 1; if !(chans < 64 - 7 && b.bit()) { break; } }
                }
                let mut bands = 1;
                if b.bit() { let incr = b.get(4); b.skip(4); n += 1; bands += incr as usize; b.skip(8 * bands); n += bands; }
                if b.bit() { b.skip(8); n += 1; }
                b.skip(8 * bands);
                n += bands;
                n
            }
            0 if cnt * 8 >= 4 + 13 + 56 => {
                b.skip(13);
                let n = ((cnt * 8 - 17) / 8).min(32);
                let text: Vec<u8> = (0..n).map(|_| b.get(8) as u8).collect();
                if text.starts_with(b"libfaac ") && text.get(8).is_some_and(|c| c.is_ascii_digit()) { self.libfaac = true; }
                b.seek(start + cnt * 8);
                cnt
            }
            _ => { b.seek(start + cnt * 8); cnt }
        }
    }

    fn cpe(&mut self, b: &mut Bits, i: usize) -> Result<(), Bad> {
        let (aot, sf, sh) = (self.asc.aot, self.asc.sf_index, self.asc.short_frame);
        let common = b.bit();
        let mut ms = 0;
        let e = &mut self.elems[i];
        let [c0, c1] = &mut e.ch;
        if common {
            ics_info(b, &mut c0.ics, aot, sf, sh)?;
            // the pair shares the window; the right channel keeps its own previous window shape
            let kb1 = c1.ics.kb[0];
            c1.ics = c0.ics.clone();
            c1.ics.kb[1] = kb1;
            if c1.ics.predictor_present && aot != 1 {
                c1.ics.ltp.present = b.bit();
                if c1.ics.ltp.present { ltp_data(b, &mut c1.ics.ltp, c1.ics.max_sfb); }
            }
            ms = b.get(2);
            if ms == 3 { return Err(Bad); }
            let n = c0.ics.num_groups * c0.ics.max_sfb;
            e.ms_mask = [false; 128];
            if ms == 1 { for m in e.ms_mask[..n].iter_mut() { *m = b.bit(); } } else if ms == 2 { e.ms_mask[..n].fill(true); }
        }
        let r0 = self.ics_pair(b, i, 0, common);
        r0?;
        self.ics_pair(b, i, 1, common)?;
        let e = &mut self.elems[i];
        let [c0, c1] = &mut e.ch;
        if common {
            // PNS in both channels of an M/S band: the same noise in both (14496-3 4.6.13.3)
            let ics = &c0.ics;
            let stride = self.n / 8;
            let mut idx = 0;
            let mut w0 = 0;
            for g in 0..ics.num_groups {
                for sfb in 0..ics.max_sfb {
                    if e.ms_mask[idx] && c0.band_type[idx] == NOISE_BT && c1.band_type[idx] == NOISE_BT {
                        let k = 2f32.powf(0.25 * (c1.sf[idx] - c0.sf[idx]) as f32);
                        for w in 0..ics.group_len[g] {
                            let off = (w0 + w) * stride;
                            for j in ics.swb[sfb] as usize..ics.swb[sfb + 1] as usize { c1.coef[off + j] = c0.coef[off + j] * k; }
                        }
                    }
                    idx += 1;
                }
                w0 += ics.group_len[g];
            }
            if ms != 0 { ms_stereo(c0, c1, &e.ms_mask, self.n / 8); }
            if aot == 1 { predict_ch(c0, sf); predict_ch(c1, sf); }
        }
        intensity(c0, c1, &e.ms_mask, ms != 0, self.n / 8);
        Ok(())
    }

    fn ics_pair(&mut self, b: &mut Bits, i: usize, c: usize, common: bool) -> Result<(), Bad> {
        let (aot, sf, sh) = (self.asc.aot, self.asc.sf_index, self.asc.short_frame);
        let mut ch = std::mem::replace(&mut self.elems[i].ch[c], Chan::new(0));
        let r = self.ics(b, &mut ch, common, aot, sf, sh);
        if r.is_ok() && aot == 1 && !common { predict_ch(&mut ch, sf); }
        self.elems[i].ch[c] = ch;
        r
    }

    /// A coupling channel element: its ICS, and the gains it adds itself with into other channels.
    fn cce(&mut self, b: &mut Bits, i: usize) -> Result<(), Bad> {
        const SCALE: [f32; 4] = [1.090_507_7, 1.189_207_1, std::f32::consts::SQRT_2, 2.0];
        let mut c = Coup::default();
        c.point = 2 * b.get(1) as u8;
        let num = b.get(3) as usize;
        let mut gains = 0;
        for _ in 0..=num {
            gains += 1;
            let kind = if b.bit() { CPE } else { SCE };
            let id = b.get(4) as u8;
            let sel = if kind == CPE { let s = b.get(2) as u8; if s == 3 { gains += 1; } s } else { 2 };
            c.targets.push((kind, id, sel));
        }
        c.point += (b.bit() as u8) | (c.point >> 1);
        let sign = b.bit();
        let scale = SCALE[b.get(2) as usize];
        let (aot, sf, sh) = (self.asc.aot, self.asc.sf_index, self.asc.short_frame);
        let mut ch = std::mem::replace(&mut self.elems[i].ch[0], Chan::new(0));
        let r = self.ics(b, &mut ch, false, aot, sf, sh);
        let books = books();
        let mut res = r;
        if res.is_ok() {
            'g: for g in 0..gains {
                let mut gain = 0i32;
                let mut cache = 1.0f32;
                let mut cge = true;
                if g > 0 {
                    cge = c.point == 3 || b.bit();
                    if cge { let Some(v) = books.sf.read(b) else { res = Err(Bad); break 'g }; gain = v - 60; }
                    cache = scale.powf(-(gain as f32));
                }
                let mut row = [0f32; 128];
                if c.point == 3 {
                    row[0] = cache;
                } else {
                    for idx in 0..ch.ics.num_groups * ch.ics.max_sfb {
                        if ch.band_type[idx] == ZERO_BT { continue; }
                        if !cge {
                            let Some(v) = books.sf.read(b) else { res = Err(Bad); break 'g };
                            let mut t = v - 60;
                            if t != 0 {
                                let mut sgn = 1.0;
                                gain += t;
                                t = gain;
                                if sign { sgn -= 2.0 * (t & 1) as f32; t >>= 1; }
                                cache = scale.powf(-(t as f32)) * sgn;
                            }
                        }
                        row[idx] = cache;
                    }
                }
                c.gains.push(row);
            }
        }
        self.elems[i].ch[0] = ch;
        self.elems[i].coup = c;
        res
    }

    fn ics(&mut self, b: &mut Bits, ch: &mut Chan, common: bool, aot: u8, sf_index: usize, short: bool) -> Result<(), Bad> {
        let r = ics_body(b, ch, common, aot, sf_index, short, &mut self.rand, self.n);
        if r.is_err() { ch.tns.present = false; ch.ics.max_sfb = 0; }
        r
    }

    /// Adds the coupling channels of `point` into element `ei` (in the frequency domain, or after the filterbank).
    fn couple(&mut self, ei: usize, point: u8) {
        let (kind, id) = (self.elems[ei].kind, self.elems[ei].id);
        let stride = self.n / 8;
        let len = self.frame_len();
        for ci in 0..self.elems.len() {
            if ci == ei || self.elems[ci].kind != CCE || !self.elems[ci].present || self.elems[ci].coup.point != point { continue; }
            let mut index = 0;
            let targets = self.elems[ci].coup.targets.clone();
            for (tk, tid, sel) in targets {
                if tk == kind && tid == id {
                    let apply = |ch: usize, index: usize, this: &mut Self| {
                        let [cce, tgt] = match get2(&mut this.elems, ci, ei) { Some(x) => x, None => return };
                        let Some(gain) = cce.coup.gains.get(index) else { return };
                        let src = &cce.ch[0];
                        let dst = &mut tgt.ch[ch];
                        if point == 3 {
                            let g = gain[0];
                            for k in 0..len { dst.out[k] += g * src.out[k]; }
                        } else {
                            let ics = &src.ics;
                            let mut idx = 0;
                            let mut w0 = 0;
                            for g in 0..ics.num_groups {
                                for sfb in 0..ics.max_sfb {
                                    if src.band_type[idx] != ZERO_BT {
                                        let gg = gain[idx];
                                        for w in 0..ics.group_len[g] {
                                            let o = (w0 + w) * stride;
                                            for k in ics.swb[sfb] as usize..ics.swb[sfb + 1] as usize { dst.coef[o + k] += gg * src.coef[o + k]; }
                                        }
                                    }
                                    idx += 1;
                                }
                                w0 += ics.group_len[g];
                            }
                        }
                    };
                    if sel != 1 { apply(0, index, self); if sel != 0 { index += 1; } }
                    if sel != 2 { apply(1, index, self); index += 1; }
                } else {
                    index += 1 + (sel == 3) as usize;
                }
            }
        }
    }

    /// After parsing: coupling, LTP, TNS, the filterbank and SBR for every element of the frame - LFEs, then
    /// coupling channels, then pairs, then single channels, as the coupling needs.
    fn synth(&mut self) {
        let n = self.n;
        let aot = self.asc.aot;
        let mut order: Vec<usize> = (0..self.elems.len()).filter(|&i| self.elems[i].present).collect();
        order.sort_by_key(|&i| { let e = &self.elems[i]; ([3u8, 2, 1, 0][e.kind as usize], e.id) });
        let has_cce = order.iter().any(|&i| self.elems[i].kind == CCE);
        for ei in order {
            let kind = self.elems[ei].kind;
            let target = kind == SCE || kind == CPE;
            if has_cce && target { self.couple(ei, 0); }
            let nc = if kind == CPE { 2 } else { 1 };
            for c in 0..nc {
                let ch = &mut self.elems[ei].ch[c];
                if aot == 4 && ch.ics.seq[0] != EIGHT_SHORT && ch.ics.predictor_present && ch.ics.ltp.present {
                    if ch.ltp_state.is_empty() { ch.ltp_state = vec![0.0; 3 * n]; }
                    let ltp = ch.ics.ltp.clone();
                    let num = if ltp.lag < n { ltp.lag + n } else { 2 * n };
                    for i in 0..2 * n {
                        self.pred_buf[i] = if i < num { ch.ltp_state[i + 2 * n - ltp.lag] * ltp.coef } else { 0.0 };
                    }
                    let shape = ch.ics.kb[0] as usize;
                    let prev = ch.ics.kb[1] as usize;
                    self.bank.ltp_forward(&mut self.pred_buf, ch.ics.seq[0], shape, prev, &mut self.pred_freq);
                    if ch.tns.present { tns_apply(&mut self.pred_freq, &ch.tns, &ch.ics, false, n); }
                    for sfb in 0..ch.ics.max_sfb.min(40) {
                        if ltp.used[sfb] {
                            for k in ch.ics.swb[sfb] as usize..ch.ics.swb[sfb + 1] as usize { ch.coef[k] += self.pred_freq[k]; }
                        }
                    }
                }
                if ch.tns.present { let tns = std::mem::take(&mut ch.tns); tns_apply(&mut ch.coef, &tns, &ch.ics, true, n); ch.tns = tns; }
            }
            if has_cce && target { self.couple(ei, 1); }
            if kind != CCE || self.elems[ei].coup.point == 3 {
                for c in 0..nc {
                    let ch = &mut self.elems[ei].ch[c];
                    let (seq, shape, prev) = (ch.ics.seq[0], ch.ics.kb[0] as usize, ch.ics.kb[1] as usize);
                    self.bank.synth(&ch.coef, seq, shape, prev, &mut ch.overlap, &mut ch.out[..n]);
                    if aot == 4 {
                        if ch.ltp_state.is_empty() { ch.ltp_state = vec![0.0; 3 * n]; }
                        ch.ltp_state.copy_within(n..2 * n, 0);
                        ch.ltp_state[n..2 * n].copy_from_slice(&ch.out[..n]);
                        ch.ltp_state[2 * n..3 * n].copy_from_slice(&ch.overlap);
                    }
                }
                let e = &mut self.elems[ei];
                if let Some(s) = e.sbr.as_mut() {
                    let [c0, c1] = &mut e.ch;
                    s.apply(&mut c0.out, &mut c1.out, self.frame_index);
                }
            }
            if has_cce && kind != LFE { self.couple(ei, 3); }
        }
    }
}

/// Two distinct elements, mutably.
fn get2(v: &mut [Elem], a: usize, b: usize) -> Option<[&mut Elem; 2]> {
    if a == b || a >= v.len() || b >= v.len() { return None; }
    if a < b { let (x, y) = v.split_at_mut(b); Some([&mut x[a], &mut y[0]]) } else { let (x, y) = v.split_at_mut(a); Some([&mut y[0], &mut x[b]]) }
}

fn predict_ch(ch: &mut Chan, sf_index: usize) {
    if ch.pred.is_empty() { ch.pred = vec![PRED0; 1024]; }
    if !ch.pred_init { ch.pred.fill(PRED0); ch.pred_init = true; }
    let ics = &ch.ics;
    if ics.seq[0] != EIGHT_SHORT {
        let max = (t::PRED_SFB_MAX[sf_index] as usize).min(ics.num_swb);
        for sfb in 0..max {
            let en = ics.predictor_present && ics.pred_used[sfb];
            for k in ics.swb[sfb] as usize..ics.swb[sfb + 1] as usize { predict(&mut ch.pred[k], &mut ch.coef[k], en); }
        }
        if ics.reset_group > 0 {
            let mut k = ics.reset_group - 1;
            while k < ch.pred.len() { ch.pred[k] = PRED0; k += 30; }
        }
    } else {
        ch.pred.fill(PRED0);
    }
}

fn ltp_data(b: &mut Bits, ltp: &mut Ltp, max_sfb: usize) {
    ltp.lag = b.get(11) as usize;
    ltp.coef = t::LTP_COEF[b.get(3) as usize];
    for sfb in 0..max_sfb.min(40) { ltp.used[sfb] = b.bit(); }
}

fn ics_info(b: &mut Bits, ics: &mut Ics, aot: u8, sf_index: usize, short: bool) -> Result<(), Bad> {
    b.skip(1); // reserved
    ics.seq[1] = ics.seq[0];
    ics.seq[0] = b.get(2) as u8;
    ics.kb[1] = ics.kb[0];
    ics.kb[0] = b.bit();
    ics.num_groups = 1;
    ics.group_len = [1; 8];
    ics.predictor_present = false;
    ics.reset_group = 0;
    ics.ltp.present = false;
    if ics.seq[0] == EIGHT_SHORT {
        ics.max_sfb = b.get(4) as usize;
        for _ in 0..7 {
            if b.bit() { ics.group_len[ics.num_groups - 1] += 1; } else { ics.num_groups += 1; ics.group_len[ics.num_groups - 1] = 1; }
        }
        ics.num_windows = 8;
        ics.swb = if short { t::SWB_120[sf_index] } else { t::SWB_128[sf_index] };
        ics.tns_max_bands = t::TNS_MAX_BANDS_128[sf_index] as usize;
    } else {
        ics.max_sfb = b.get(6) as usize;
        ics.num_windows = 1;
        ics.swb = if short { t::SWB_960[sf_index] } else { t::SWB_1024[sf_index] };
        ics.tns_max_bands = t::TNS_MAX_BANDS_1024[sf_index] as usize;
        ics.predictor_present = b.bit();
        if ics.predictor_present {
            match aot {
                1 => {
                    if b.bit() {
                        ics.reset_group = b.get(5) as usize;
                        if ics.reset_group == 0 || ics.reset_group > 30 { return Err(Bad); }
                    }
                    let n = ics.max_sfb.min(t::PRED_SFB_MAX[sf_index] as usize);
                    for sfb in 0..n { ics.pred_used[sfb] = b.bit(); }
                }
                4 => {
                    ics.ltp.present = b.bit();
                    if ics.ltp.present { ltp_data(b, &mut ics.ltp, ics.max_sfb); }
                }
                _ => return Err(Bad),
            }
        }
    }
    ics.num_swb = ics.swb.len() - 1;
    if ics.max_sfb > ics.num_swb { ics.max_sfb = 0; return Err(Bad); }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ics_body(b: &mut Bits, ch: &mut Chan, common: bool, aot: u8, sf_index: usize, short: bool, rand: &mut u32, n: usize) -> Result<(), Bad> {
    let books = books();
    let global_gain = b.get(8) as i32;
    if !common { ics_info(b, &mut ch.ics, aot, sf_index, short)?; }
    let ics = &ch.ics;
    let is8 = ics.seq[0] == EIGHT_SHORT;
    // section data
    let bits = if is8 { 3 } else { 5 };
    let esc = (1 << bits) - 1;
    for g in 0..ics.num_groups {
        let mut k = 0;
        while k < ics.max_sfb {
            let cb = b.get(4) as u8;
            if cb == 12 { return Err(Bad); }
            let mut end = k;
            loop {
                let inc = b.get(bits) as usize;
                end += inc;
                if b.over() || end > ics.max_sfb { return Err(Bad); }
                if inc != esc { break; }
            }
            for s in k..end { ch.band_type[g * ics.max_sfb + s] = cb; }
            k = end;
        }
    }
    // scalefactors
    let mut off = [global_gain, global_gain - 90, 0];
    let mut noise_first = true;
    for idx in 0..ics.num_groups * ics.max_sfb {
        match ch.band_type[idx] {
            ZERO_BT => ch.sf[idx] = 0,
            INTENSITY_BT | INTENSITY_BT2 => {
                off[2] += books.sf.read(b).ok_or(Bad)? - 60;
                ch.sf[idx] = off[2].clamp(-155, 100);
            }
            NOISE_BT => {
                if noise_first { noise_first = false; off[1] += b.get(9) as i32 - 256; } else { off[1] += books.sf.read(b).ok_or(Bad)? - 60; }
                ch.sf[idx] = off[1].clamp(-100, 155);
            }
            _ => {
                off[0] += books.sf.read(b).ok_or(Bad)? - 60;
                if !(0..=255).contains(&off[0]) { return Err(Bad); }
                ch.sf[idx] = off[0] - 100;
            }
        }
    }
    // pulses
    let mut pulses: [(usize, i32); 4] = [(0, 0); 4];
    let mut npulse = 0;
    if b.bit() {
        if is8 { return Err(Bad); }
        npulse = b.get(2) as usize + 1;
        let start = b.get(6) as usize;
        if start >= ics.num_swb { return Err(Bad); }
        let mut pos = ics.swb[start] as usize + b.get(5) as usize;
        let top = ics.swb[ics.num_swb] as usize;
        if pos >= top { return Err(Bad); }
        pulses[0] = (pos, b.get(4) as i32);
        for p in pulses.iter_mut().take(npulse).skip(1) {
            pos += b.get(5) as usize;
            if pos >= top { return Err(Bad); }
            *p = (pos, b.get(4) as i32);
        }
    }
    // TNS
    ch.tns.present = b.bit();
    if ch.tns.present {
        let tns = &mut ch.tns;
        let max_order = if is8 { 7 } else if aot == 1 { 20 } else { 12 };
        for w in 0..ics.num_windows {
            tns.n_filt[w] = b.get(if is8 { 1 } else { 2 }) as u8;
            if tns.n_filt[w] == 0 { continue; }
            let res = b.get(1) as usize;
            for f in 0..tns.n_filt[w] as usize {
                tns.length[w][f] = b.get(if is8 { 4 } else { 6 }) as u8;
                tns.order[w][f] = b.get(if is8 { 3 } else { 5 }) as u8;
                if tns.order[w][f] as usize > max_order { tns.order[w][f] = 0; return Err(Bad); }
                if tns.order[w][f] > 0 {
                    tns.direction[w][f] = b.bit();
                    let compress = b.get(1) as usize;
                    let len = res + 3 - compress;
                    let map: &[f32] = match 2 * compress + res { 0 => &t::TNS_TMP2_MAP_0_3, 1 => &t::TNS_TMP2_MAP_0_4, 2 => &t::TNS_TMP2_MAP_1_3, _ => &t::TNS_TMP2_MAP_1_4 };
                    for i in 0..tns.order[w][f] as usize { tns.coef[w][f][i] = map[b.get(len as u32) as usize]; }
                }
            }
        }
    }
    // gain control (SSR): skipped
    if b.bit() {
        const MODE: [[u32; 3]; 4] = [[1, 0, 5], [2, 1, 2], [8, 0, 2], [2, 1, 5]];
        let m = MODE[ics.seq[0] as usize];
        let max_band = b.get(2);
        for _ in 0..max_band {
            for wd in 0..m[0] {
                let adj = b.get(3);
                for _ in 0..adj { b.skip(4 + if wd == 0 && m[1] != 0 { 4 } else { m[2] as usize }); }
            }
        }
    }
    // spectral data
    let stride = n / 8;
    ch.coef.fill(0.0);
    let mut q = [0i32; 1024];
    let mut idx = 0;
    let mut w0 = 0;
    for g in 0..ics.num_groups {
        for sfb in 0..ics.max_sfb {
            let cb = ch.band_type[idx];
            let (lo, hi) = (ics.swb[sfb] as usize, ics.swb[sfb + 1] as usize);
            if cb == NOISE_BT {
                for w in 0..ics.group_len[g] {
                    let o = (w0 + w) * stride;
                    let mut energy = 0.0f32;
                    for k in lo..hi {
                        *rand = rand.wrapping_mul(1664525).wrapping_add(1013904223);
                        let v = *rand as i32 as f32;
                        ch.coef[o + k] = v;
                        energy += v * v;
                    }
                    let scale = 2f32.powf(0.25 * ch.sf[idx] as f32) / energy.sqrt();
                    for k in lo..hi { ch.coef[o + k] *= scale; }
                }
            } else if cb != ZERO_BT && cb < NOISE_BT {
                let vlc = &books.spec[cb as usize - 1];
                let un = &books.unpack[cb as usize - 1];
                let quad = cb < 5;
                let unsigned = !matches!(cb, 1 | 2 | 5 | 6);
                for w in 0..ics.group_len[g] {
                    let o = (w0 + w) * stride;
                    let mut k = lo;
                    while k < hi {
                        let sym = vlc.read(b).ok_or(Bad)? as usize;
                        let v = un[sym];
                        let cnt = if quad { 4 } else { 2 };
                        for j in 0..cnt {
                            let mut x = v[j] as i32;
                            if unsigned && x != 0 && b.bit() { x = -x; }
                            q[(o + k + j).min(1023)] = x;
                        }
                        if cb == 11 {
                            for j in 0..2 {
                                let x = q[o + k + j];
                                if x.abs() == 16 {
                                    let mut nb = 0;
                                    while b.bit() { nb += 1; if nb > 8 { return Err(Bad); } }
                                    let mag = (1 << (nb + 4)) + b.get(nb + 4) as i32;
                                    q[o + k + j] = if x < 0 { -mag } else { mag };
                                }
                            }
                        }
                        k += cnt;
                    }
                    if b.over() { return Err(Bad); }
                }
            }
            idx += 1;
        }
        w0 += ics.group_len[g];
    }
    // pulses go onto the quantised values
    for &(pos, amp) in pulses.iter().take(npulse) {
        let mut s = 0;
        while ics.swb[s + 1] as usize <= pos { s += 1; }
        let bt = ch.band_type[s];
        if bt != NOISE_BT && bt != ZERO_BT && bt < INTENSITY_BT2 {
            let x = q[pos];
            q[pos] = if x > 0 { x + amp } else { x - amp };
        }
    }
    // dequantise
    idx = 0;
    w0 = 0;
    for g in 0..ics.num_groups {
        for sfb in 0..ics.max_sfb {
            let cb = ch.band_type[idx];
            if cb != ZERO_BT && cb < NOISE_BT {
                let gain = 2f64.powf(0.25 * ch.sf[idx] as f64) as f32;
                let (lo, hi) = (ics.swb[sfb] as usize, ics.swb[sfb + 1] as usize);
                for w in 0..ics.group_len[g] {
                    let o = (w0 + w) * stride;
                    for k in lo..hi {
                        let x = q[o + k];
                        let m = x.unsigned_abs() as usize;
                        let v = if m < 8192 { books.pow43[m] } else { (m as f32).powf(4.0 / 3.0) };
                        ch.coef[o + k] = if x < 0 { -v * gain } else { v * gain };
                    }
                }
            }
            idx += 1;
        }
        w0 += ics.group_len[g];
    }
    if b.over() { return Err(Bad); }
    Ok(())
}

fn ms_stereo(c0: &mut Chan, c1: &mut Chan, mask: &[bool; 128], stride: usize) {
    let ics = &c0.ics;
    let mut idx = 0;
    let mut w0 = 0;
    for g in 0..ics.num_groups {
        for sfb in 0..ics.max_sfb {
            if mask[idx] && c0.band_type[idx] < NOISE_BT && c1.band_type[idx] < NOISE_BT {
                for w in 0..ics.group_len[g] {
                    let o = (w0 + w) * stride;
                    for k in ics.swb[sfb] as usize..ics.swb[sfb + 1] as usize {
                        let (m, s) = (c0.coef[o + k], c1.coef[o + k]);
                        c0.coef[o + k] = m + s;
                        c1.coef[o + k] = m - s;
                    }
                }
            }
            idx += 1;
        }
        w0 += ics.group_len[g];
    }
}

fn intensity(c0: &mut Chan, c1: &mut Chan, mask: &[bool; 128], ms: bool, stride: usize) {
    let ics = &c1.ics;
    let mut idx = 0;
    let mut w0 = 0;
    for g in 0..ics.num_groups {
        for sfb in 0..ics.max_sfb {
            let bt = c1.band_type[idx];
            if bt == INTENSITY_BT || bt == INTENSITY_BT2 {
                let mut c = if bt == INTENSITY_BT { 1.0 } else { -1.0 };
                if ms && mask[idx] { c = -c; }
                let scale = c * 0.5f64.powf(0.25 * c1.sf[idx] as f64) as f32;
                for w in 0..ics.group_len[g] {
                    let o = (w0 + w) * stride;
                    for k in ics.swb[sfb] as usize..ics.swb[sfb + 1] as usize { c1.coef[o + k] = c0.coef[o + k] * scale; }
                }
            }
            idx += 1;
        }
        w0 += ics.group_len[g];
    }
}

/// TNS: all-pole filtering when decoding (`decode`), all-zero for the LTP prediction.
fn tns_apply(coef: &mut [f32], tns: &Tns, ics: &Ics, decode: bool, n: usize) {
    let mmm = ics.tns_max_bands.min(ics.max_sfb);
    if mmm == 0 { return; }
    let stride = n / 8;
    for w in 0..ics.num_windows {
        let mut bottom = ics.num_swb;
        for f in 0..tns.n_filt[w] as usize {
            let top = bottom;
            bottom = top.saturating_sub(tns.length[w][f] as usize);
            let order = tns.order[w][f] as usize;
            if order == 0 { continue; }
            // reflection → LPC coefficients (step-up recursion)
            let mut lpc = [0f32; 20];
            for i in 0..order {
                let r = -tns.coef[w][f][i];
                lpc[i] = r;
                for j in 0..(i + 1) >> 1 {
                    let (fj, bj) = (lpc[j], lpc[i - 1 - j]);
                    lpc[j] = fj + r * bj;
                    lpc[i - 1 - j] = bj + r * fj;
                }
            }
            let start = ics.swb[bottom.min(mmm)] as usize;
            let end = ics.swb[top.min(mmm)] as usize;
            if end <= start { continue; }
            let size = end - start;
            let base = w * stride;
            if decode {
                if tns.direction[w][f] {
                    for m in 0..size {
                        let p = base + end - 1 - m;
                        let mut v = coef[p];
                        for i in 1..=m.min(order) { v -= coef[p + i] * lpc[i - 1]; }
                        coef[p] = v;
                    }
                } else {
                    for m in 0..size {
                        let p = base + start + m;
                        let mut v = coef[p];
                        for i in 1..=m.min(order) { v -= coef[p - i] * lpc[i - 1]; }
                        coef[p] = v;
                    }
                }
            } else {
                let mut tmp = [0f32; 21];
                for m in 0..size {
                    let p = if tns.direction[w][f] { base + end - 1 - m } else { base + start + m };
                    tmp[0] = coef[p];
                    let mut v = coef[p];
                    for i in 1..=m.min(order) { v += tmp[i] * lpc[i - 1]; }
                    coef[p] = v;
                    for i in (1..=order).rev() { tmp[i] = tmp[i - 1]; }
                }
            }
        }
    }
}

#[allow(dead_code)]
pub fn long_seq(s: u8) -> bool { s == ONLY_LONG || s == LONG_START }

