//! ATRAC3plus (ATRAC-X: PSP/PS3 .at3, OpenMG .oma/.aa3, mono … 7.1). A frame codes 2048 samples per channel
//! as 16 PQF subbands of 128: per channel unit (mono or a jointly coded pair) quant-unit word lengths, scale
//! factors and code table indexes, each with several prediction modes, then Huffman-coded spectra, window shapes,
//! gain control and GHA sine tones. Synthesis: per subband an IMDCT with sine / steep windows, gain compensation
//! and overlap, the tones added, then a 384-tap inverse PQF. Power compensation adds shaped noise to quiet units.
use super::at3p_tab as t;
use super::dsp::{sext, Bits, Gain, GainComp, Imdct, Vlc};
use super::Codec;

const SUBBANDS: usize = 16;
const SB_SAMPLES: usize = 128;
const FRAME: usize = 2048;
const POWER_COMP_OFF: u8 = 15;
const MONO: u32 = 0;
const STEREO: u32 = 1;

struct Tabs {
    wl: Vec<Vlc>, ct: Vec<Vlc>, sf: Vec<Vlc>, spec: Vec<Vlc>, spec_map: Vec<usize>, gain: Vec<Vlc>, tone: Vec<Vlc>,
    sine: Vec<f32>, hann: Vec<f32>, amp_sf: [f32; 64], sine128: Vec<f32>, sine64: Vec<f32>,
}

/// A canonical code from its count of codes per length 1…12, symbols taken in order from `xlat`.
fn canonical(cb: &[i16], xlat: &[u8], at: &mut usize) -> Vlc {
    let mut lens = Vec::new();
    for (b, &n) in cb.iter().enumerate().take(12) { for _ in 0..(n as u8) { lens.push(b as u8 + 1); } }
    let syms: Vec<i32> = xlat[*at..*at + lens.len()].iter().map(|&s| s as i32).collect();
    *at += lens.len();
    Vlc::from_lengths(&lens, &syms)
}
fn canonical_u8(cb: &[u8], xlat: &[u8], at: &mut usize) -> Vlc {
    let c: Vec<i16> = cb.iter().map(|&v| v as i16).collect();
    canonical(&c, xlat, at)
}

fn tabs() -> &'static Tabs {
    static T: std::sync::OnceLock<Tabs> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let (mut wl, mut ct) = (Vec::new(), Vec::new());
        let mut at = 0;
        for i in 0..4 {
            wl.push(canonical_u8(&t::WL_CBS[i * 12..i * 12 + 12], &t::WL_CT_XLATS, &mut at));
            ct.push(canonical_u8(&t::CT_CBS[i * 12..i * 12 + 12], &t::WL_CT_XLATS, &mut at));
        }
        let mut at = 0;
        let sf = (0..8).map(|i| canonical_u8(&t::SF_CBS[i * 12..i * 12 + 12], &t::SF_XLATS, &mut at)).collect();
        let (mut spec, mut spec_map) = (Vec::new(), Vec::new());
        let mut at = 0;
        for i in 0..112 {
            let row = &t::SPECTRA_CBS[i * 12..i * 12 + 12];
            if row[0] >= 0 {
                spec_map.push(spec.len());
                spec.push(canonical(row, &t::SPECTRA_XLATS, &mut at));
            } else {
                let m = spec_map[(-row[0]) as usize];
                spec_map.push(m);
            }
        }
        let mut at = 0;
        let gain = (0..11).map(|i| canonical_u8(&t::GAIN_CBS[i * 12..i * 12 + 12], &t::GAIN_XLATS, &mut at)).collect();
        let mut at = 0;
        let tone = (0..7).map(|i| canonical_u8(&t::TONE_CBS[i * 12..i * 12 + 12], &t::TONE_XLATS, &mut at)).collect();
        let two_pi = 2.0 * std::f64::consts::PI;
        Tabs {
            wl, ct, sf, spec, spec_map, gain, tone,
            sine: (0..2048).map(|i| (two_pi * i as f64 / 2048.0).sin() as f32).collect(),
            hann: (0..256).map(|i| ((1.0 - (two_pi * i as f64 / 256.0).cos()) as f32) * 0.5).collect(),
            amp_sf: std::array::from_fn(|i| 2f32.powf((i as f32 - 3.0) / 4.0)),
            sine128: super::dsp::sine_window(128),
            sine64: super::dsp::sine_window(64),
        }
    })
}

#[derive(Clone, Copy, Default)]
struct Env { has_start: bool, has_stop: bool, start: i32, stop: i32 }
#[derive(Clone, Copy, Default)]
struct Waves { pend: Env, curr: Env, num: usize, start: usize }
#[derive(Clone, Copy, Default)]
struct Wave { freq: i32, amp_sf: i32, amp_idx: i32, phase: i32 }
#[derive(Clone, Copy)]
struct Synth { present: bool, amp_mode: bool, bands: usize, sharing: [u8; 16], master: [u8; 16], invert: [u8; 16], index: usize, waves: [Wave; 48] }
impl Default for Synth {
    fn default() -> Self { Synth { present: false, amp_mode: false, bands: 0, sharing: [0; 16], master: [0; 16], invert: [0; 16], index: 0, waves: [Wave::default(); 48] } }
}

#[derive(Clone)]
struct Chan {
    num: usize,
    coded_vals: usize,
    fill_mode: u32,
    split: usize,
    table_type: usize,
    wl: [i32; 32],
    sf: [i32; 32],
    ct: [i32; 32],
    spec: Vec<i16>,
    power: [u8; 5],
    /// window shapes, gain data and tones of this frame ([cur]) and the previous one ([cur ^ 1])
    wnd: [[u8; 16]; 2],
    gain: [[Gain; 16]; 2],
    gain_sbs: usize,
    tones: [[Waves; 16]; 2],
    cur: usize,
}
impl Chan {
    fn new(num: usize) -> Chan {
        Chan {
            num, coded_vals: 0, fill_mode: 0, split: 0, table_type: 0, wl: [0; 32], sf: [0; 32], ct: [0; 32], spec: vec![0; FRAME],
            power: [POWER_COMP_OFF; 5], wnd: [[0; 16]; 2], gain: [[Gain::default(); 16]; 2], gain_sbs: 0, tones: [[Waves::default(); 16]; 2], cur: 0,
        }
    }
}

struct Ipqf { b1: [[f32; 8]; 24], b2: [[f32; 8]; 24], pos: usize }

struct Unit {
    kind: u32,
    nqu: usize,
    nsb: usize,
    used: usize,
    coded_sb: usize,
    mute: bool,
    full_table: bool,
    swap: [u8; 16],
    negate: [u8; 16],
    ch: [Chan; 2],
    synth: [Synth; 2],
    wcur: usize,
    ipqf: [Ipqf; 2],
    prev: [Vec<f32>; 2],
}

type R = Result<(), ()>;

/// (reference channel 0 when decoding channel 1, the channel being decoded)
fn pair(ch: &mut [Chan; 2], n: usize) -> (Option<&Chan>, &mut Chan) {
    let (a, b) = ch.split_at_mut(1);
    if n == 0 { (None, &mut a[0]) } else { (Some(&a[0]), &mut b[0]) }
}

fn log2(v: i32) -> u32 { if v <= 1 { 0 } else { 31 - (v as u32).leading_zeros() } }

fn num_coded_units(b: &mut Bits, c: &mut Chan, nqu: usize) -> R {
    c.fill_mode = b.get(2);
    if c.fill_mode == 0 {
        c.coded_vals = nqu;
    } else {
        c.coded_vals = b.get(5) as usize;
        if c.coded_vals > nqu { return Err(()); }
        if c.fill_mode == 3 { c.split = b.get(2) as usize + (c.num << 1) + 1; }
    }
    Ok(())
}

fn vq_shape(start: i32, shape: &[i16], dst: &mut [i32], n: usize) {
    if n == 0 { return; }
    dst[0] = start; dst[1] = start; dst[2] = start;
    for i in 3..n { dst[i] = start - shape[t::QU_NUM_TO_SEG[i] as usize - 1] as i32; }
}

fn decode_wordlen(b: &mut Bits, u: &mut Unit, n: usize) -> R {
    let tb = tabs();
    let nqu = u.nqu;
    let (rf, c) = pair(&mut u.ch, n);
    let mut weight = 0usize;
    c.fill_mode = 0;
    match b.get(2) {
        0 => for i in 0..nqu { c.wl[i] = b.get(3) as i32; },
        1 => {
            if let Some(rf) = rf {
                num_coded_units(b, c, nqu)?;
                if c.coded_vals > 0 {
                    let v = &tb.wl[b.get(2) as usize];
                    for i in 0..c.coded_vals { c.wl[i] = (rf.wl[i] + v.read(b)) & 7; }
                }
            } else {
                weight = b.get(2) as usize;
                num_coded_units(b, c, nqu)?;
                if c.coded_vals > 0 {
                    let pos = b.get(5) as usize;
                    if pos > c.coded_vals { return Err(()); }
                    let delta_bits = b.get(2);
                    let min = b.get(3) as i32;
                    for i in 0..pos { c.wl[i] = b.get(3) as i32; }
                    for i in pos..c.coded_vals { c.wl[i] = (min + b.get(delta_bits) as i32) & 7; }
                }
            }
        }
        2 => {
            num_coded_units(b, c, nqu)?;
            if let (Some(rf), true) = (rf, c.coded_vals > 0) {
                let v = &tb.wl[b.get(2) as usize];
                c.wl[0] = (rf.wl[0] + v.read(b)) & 7;
                for i in 1..c.coded_vals {
                    let diff = rf.wl[i] - rf.wl[i - 1];
                    c.wl[i] = (c.wl[i - 1] + diff + v.read(b)) & 7;
                }
            } else if c.coded_vals > 0 {
                let flag = b.get1();
                let v = &tb.wl[b.get1() as usize];
                let start = b.get(3) as usize;
                let shape = b.get(4) as usize;
                let o = (start * 16 + shape) * 9;
                vq_shape(start as i32, &t::WL_SHAPES[o..o + 9], &mut c.wl, c.coded_vals);
                if flag == 0 {
                    for i in 0..c.coded_vals { c.wl[i] = (c.wl[i] + v.read(b)) & 7; }
                } else {
                    let mut i = 0;
                    while i < (c.coded_vals & !1) {
                        if b.get1() == 0 {
                            c.wl[i] = (c.wl[i] + v.read(b)) & 7;
                            c.wl[i + 1] = (c.wl[i + 1] + v.read(b)) & 7;
                        }
                        i += 2;
                    }
                    if c.coded_vals & 1 != 0 { c.wl[i] = (c.wl[i] + v.read(b)) & 7; }
                }
            }
        }
        _ => {
            weight = b.get(2) as usize;
            num_coded_units(b, c, nqu)?;
            if c.coded_vals > 0 {
                let v = &tb.wl[b.get(2) as usize];
                c.wl[0] = b.get(3) as i32;
                for i in 1..c.coded_vals { c.wl[i] = (c.wl[i - 1] + v.read(b)) & 7; }
            }
        }
    }
    if c.fill_mode == 2 {
        for i in c.coded_vals..nqu { c.wl[i] = if n != 0 { b.get1() as i32 } else { 1 }; }
    } else if c.fill_mode == 3 {
        let pos = if n != 0 { c.coded_vals + c.split } else { nqu.saturating_sub(c.split) }.min(32);
        for i in c.coded_vals..pos { c.wl[i] = 1; }
    }
    if weight > 0 {
        let w = &t::WL_WEIGHTS[(n * 3 + weight - 1) * 32..];
        for i in 0..nqu {
            c.wl[i] += w[i] as i32;
            if !(0..=7).contains(&c.wl[i]) { return Err(()); }
        }
    }
    Ok(())
}

fn sf_vq(b: &mut Bits, dst: &mut [i32], n: usize) {
    let start = b.get(6) as i32;
    let s = b.get(6) as usize * 9;
    vq_shape(start, &t::SF_SHAPES[s..s + 9], dst, n);
}

fn decode_sf(b: &mut Bits, u: &mut Unit, n: usize) -> R {
    let tb = tabs();
    let used = u.used;
    let (rf, c) = pair(&mut u.ch, n);
    let mut weight = 0usize;
    match b.get(2) {
        0 => for i in 0..used { c.sf[i] = b.get(6) as i32; },
        1 => {
            if let Some(rf) = rf {
                let v = &tb.sf[b.get(2) as usize];
                for i in 0..used { c.sf[i] = (rf.sf[i] + v.read(b)) & 0x3F; }
            } else {
                weight = b.get(2) as usize;
                if weight == 3 {
                    sf_vq(b, &mut c.sf, used);
                    let long = b.get(5) as usize;
                    let delta_bits = b.get(2);
                    let min = b.get(4) as i32 - 7;
                    for i in 0..long.min(32) { c.sf[i] = (c.sf[i] + b.get(4) as i32 - 7) & 0x3F; }
                    for i in long..used { c.sf[i] = (c.sf[i] + min + b.get(delta_bits) as i32) & 0x3F; }
                } else {
                    let long = b.get(5) as usize;
                    let delta_bits = b.get(3);
                    let min = b.get(6) as i32;
                    if long > used || delta_bits == 7 { return Err(()); }
                    for i in 0..long { c.sf[i] = b.get(6) as i32; }
                    for i in long..used { c.sf[i] = (min + b.get(delta_bits) as i32) & 0x3F; }
                }
            }
        }
        2 => {
            if let Some(rf) = rf {
                let v = &tb.sf[b.get(2) as usize];
                c.sf[0] = (rf.sf[0] + v.read(b)) & 0x3F;
                for i in 1..used {
                    let diff = rf.sf[i] - rf.sf[i - 1];
                    c.sf[i] = (c.sf[i - 1] + diff + v.read(b)) & 0x3F;
                }
            } else {
                let v = &tb.sf[b.get(2) as usize + 4];
                sf_vq(b, &mut c.sf, used);
                for i in 0..used { c.sf[i] = (c.sf[i] + sext(v.read(b) as u32, 4)) & 0x3F; }
            }
        }
        _ => {
            if let Some(rf) = rf {
                c.sf[..used].copy_from_slice(&rf.sf[..used]);
            } else {
                weight = b.get(2) as usize;
                let sel = b.get(2) as usize;
                if weight == 3 {
                    let v = &tb.sf[sel + 4];
                    sf_vq(b, &mut c.sf, used);
                    let mut diff = (b.get(4) as i32 + 56) & 0x3F;
                    c.sf[0] = (c.sf[0] + diff) & 0x3F;
                    for i in 1..used {
                        diff = (diff + sext(v.read(b) as u32, 4)) & 0x3F;
                        c.sf[i] = (diff + c.sf[i]) & 0x3F;
                    }
                } else {
                    let v = &tb.sf[sel];
                    c.sf[0] = b.get(6) as i32;
                    for i in 1..used { c.sf[i] = (c.sf[i - 1] + v.read(b)) & 0x3F; }
                }
            }
        }
    }
    if weight > 0 && weight < 3 {
        let w = &t::SF_WEIGHTS[(weight - 1) * 32..];
        for i in 0..used {
            c.sf[i] -= w[i] as i32;
            if !(0..=63).contains(&c.sf[i]) { return Err(()); }
        }
    }
    Ok(())
}

fn decode_code_tab(b: &mut Bits, u: &mut Unit, n: usize) -> R {
    let tb = tabs();
    let (used, full) = (u.used, u.full_table);
    let mask = if full { 7 } else { 3 };
    let (rf, c) = pair(&mut u.ch, n);
    c.table_type = b.get1() as usize;
    let mode = b.get(2);
    if mode == 3 && rf.is_none() { return Ok(()); }
    let nvals = if b.get1() != 0 { let v = b.get(5) as usize; if v > used { return Err(()); } v } else { used };
    let mut pred = 0i32;
    for i in 0..nvals {
        if c.wl[i] != 0 {
            c.ct[i] = match mode {
                0 => b.get(if full { 3 } else { 2 }) as i32,
                1 => tb.ct[if full { 1 } else { 0 }].read(b),
                2 => {
                    let v = if i == 0 { tb.ct[if full { 1 } else { 0 }].read(b) } else { (pred + tb.ct[if full { 2 } else { 0 }].read(b)) & mask };
                    pred = v;
                    v
                }
                _ => (rf.unwrap().ct[i] + tb.ct[if full { 3 } else { 0 }].read(b)) & mask,
            };
        } else if rf.is_some_and(|r| r.wl[i] != 0) {
            c.ct[i] = b.get1() as i32;
        }
    }
    Ok(())
}

fn decode_qu_spectra(b: &mut Bits, tab: &[u8], v: &Vlc, out: &mut [i16], nspecs: usize) {
    let (group, ncoef, bits, signed) = (tab[0] as usize, tab[1] as usize, tab[2] as u32, tab[3] != 0);
    let mask = (1u32 << bits) - 1;
    let mut pos = 0usize;
    while pos < nspecs {
        if group == 1 || b.get1() != 0 {
            for _ in 0..group {
                let mut val = v.read(b) as u32;
                for _ in 0..ncoef {
                    let mut cf = (val & mask) as i32;
                    if signed { cf = sext(cf as u32, bits); } else if cf != 0 && b.get1() != 0 { cf = -cf; }
                    if pos < out.len() { out[pos] = cf as i16; }
                    pos += 1;
                    val >>= bits;
                }
            }
        } else {
            pos += group * ncoef;
        }
    }
}

fn decode_spectrum(b: &mut Bits, u: &mut Unit, nch: usize) {
    let tb = tabs();
    for n in 0..nch {
        let (rf, c) = pair(&mut u.ch, n);
        c.spec.fill(0);
        c.power = [POWER_COMP_OFF; 5];
        for qu in 0..u.used {
            let (p0, p1) = (t::QU_TO_SPEC_POS[qu] as usize, t::QU_TO_SPEC_POS[qu + 1] as usize);
            let wl = c.wl[qu];
            let mut ct = c.ct[qu];
            if wl > 0 {
                if !u.full_table { ct = t::CT_RESTRICTED_TO_FULL[(c.table_type * 7 + wl as usize - 1) * 4 + (ct & 3) as usize] as i32; }
                let ti = (c.table_type * 8 + (ct & 7) as usize) * 7 + wl as usize - 1;
                decode_qu_spectra(b, &t::SPECTRA_TABS[ti * 4..ti * 4 + 4], &tb.spec[tb.spec_map[ti]], &mut c.spec[p0..], p1 - p0);
            } else if let Some(rf) = rf {
                if rf.wl[qu] != 0 && ct == 0 {
                    c.spec[p0..p1].copy_from_slice(&rf.spec[p0..p1]);
                    c.wl[qu] = rf.wl[qu];
                }
            }
        }
        if u.used > 2 {
            let k = t::SUBBAND_TO_NUM_POWGRPS[u.coded_sb - 1] as usize;
            for i in 0..k.min(5) { c.power[i] = b.get(4) as u8; }
        }
    }
}

/// Subband flags: none, all, or one bit each; the flag array beyond `n` keeps what it had.
fn subband_flags(b: &mut Bits, out: &mut [u8; 16], n: usize) -> bool {
    let n = n.min(16);
    out[..n].fill(0);
    let r = b.get1() != 0;
    if r {
        if b.get1() != 0 { for f in out.iter_mut().take(n) { *f = b.get1() as u8; } } else { out[..n].fill(1); }
    }
    r
}

fn gainc_npoints(b: &mut Bits, u: &mut Unit, n: usize, coded: usize) -> R {
    let tb = tabs();
    let (rf, c) = pair(&mut u.ch, n);
    let g = &mut c.gain[c.cur];
    match b.get(2) {
        0 => for x in g.iter_mut().take(coded) { x.n = b.get(3) as usize; },
        1 => for x in g.iter_mut().take(coded) { x.n = (tb.gain[0].read(b) & 7) as usize; },
        2 => {
            if let Some(rf) = rf {
                let rg = &rf.gain[rf.cur];
                for i in 0..coded { g[i].n = ((rg[i].n as i32 + tb.gain[1].read(b)) & 7) as usize; }
            } else {
                g[0].n = (tb.gain[0].read(b) & 7) as usize;
                for i in 1..coded { g[i].n = ((g[i - 1].n as i32 + tb.gain[1].read(b)) & 7) as usize; }
            }
        }
        _ => {
            if let Some(rf) = rf {
                let rg = &rf.gain[rf.cur];
                for i in 0..coded { g[i].n = rg[i].n; }
            } else {
                let delta_bits = b.get(2);
                let min = b.get(3) as usize;
                for x in g.iter_mut().take(coded) {
                    x.n = min + b.get(delta_bits) as usize;
                    if x.n > 7 { return Err(()); }
                }
            }
        }
    }
    Ok(())
}

fn level_mode3s(dst: &mut Gain, r: &Gain) { for i in 0..dst.n { dst.lev[i] = if i >= r.n { 7 } else { r.lev[i] }; } }
fn level_mode1m(b: &mut Bits, dst: &mut Gain) {
    let tb = tabs();
    if dst.n > 0 { dst.lev[0] = tb.gain[2].read(b); }
    for i in 1..dst.n { dst.lev[i] = (dst.lev[i - 1] + tb.gain[3].read(b)) & 0xF; }
}

fn gainc_levels(b: &mut Bits, u: &mut Unit, n: usize, coded: usize) -> R {
    let tb = tabs();
    let (rf, c) = pair(&mut u.ch, n);
    let g = &mut c.gain[c.cur];
    match b.get(2) {
        0 => for x in g.iter_mut().take(coded) { for i in 0..x.n { x.lev[i] = b.get(4) as i32; } },
        1 => {
            if let Some(rf) = rf {
                let rg = &rf.gain[rf.cur];
                for sb in 0..coded {
                    for i in 0..g[sb].n {
                        let pred = if i >= rg[sb].n { 7 } else { rg[sb].lev[i] };
                        g[sb].lev[i] = (pred + tb.gain[5].read(b)) & 0xF;
                    }
                }
            } else {
                for x in g.iter_mut().take(coded) { level_mode1m(b, x); }
            }
        }
        2 => {
            if let Some(rf) = rf {
                let rg = &rf.gain[rf.cur];
                for sb in 0..coded {
                    if g[sb].n > 0 { if b.get1() != 0 { level_mode1m(b, &mut g[sb]); } else { level_mode3s(&mut g[sb], &rg[sb]); } }
                }
            } else {
                if g[0].n > 0 { level_mode1m(b, &mut g[0]); }
                for sb in 1..coded {
                    for i in 0..g[sb].n {
                        let pred = if i >= g[sb - 1].n { 7 } else { g[sb - 1].lev[i] };
                        g[sb].lev[i] = (pred + tb.gain[4].read(b)) & 0xF;
                    }
                }
            }
        }
        _ => {
            if let Some(rf) = rf {
                let rg = &rf.gain[rf.cur];
                for sb in 0..coded { level_mode3s(&mut g[sb], &rg[sb]); }
            } else {
                let delta_bits = b.get(2);
                let min = b.get(4) as i32;
                for x in g.iter_mut().take(coded) {
                    for i in 0..x.n {
                        x.lev[i] = min + b.get(delta_bits) as i32;
                        if x.lev[i] > 15 { return Err(()); }
                    }
                }
            }
        }
    }
    Ok(())
}

fn loc_mode0(b: &mut Bits, d: &mut Gain, pos: usize) {
    if pos == 0 || d.loc[pos - 1] < 15 {
        d.loc[pos] = b.get(5) as i32;
    } else if d.loc[pos - 1] >= 30 {
        d.loc[pos] = 31;
    } else {
        let bits = log2(30 - d.loc[pos - 1]) + 1;
        d.loc[pos] = d.loc[pos - 1] + b.get(bits) as i32 + 1;
    }
}
fn loc_mode1(b: &mut Bits, d: &mut Gain) {
    let tb = tabs();
    if d.n > 0 {
        d.loc[0] = b.get(5) as i32;
        for i in 1..d.n {
            let v = if d.lev[i] <= d.lev[i - 1] { &tb.gain[7] } else { &tb.gain[9] };
            d.loc[i] = d.loc[i - 1] + v.read(b);
        }
    }
}

fn gainc_locs(b: &mut Bits, u: &mut Unit, n: usize, coded: usize) -> R {
    let tb = tabs();
    let (rf, c) = pair(&mut u.ch, n);
    let g = &mut c.gain[c.cur];
    match b.get(2) {
        0 => for x in g.iter_mut().take(coded) { for i in 0..x.n { loc_mode0(b, x, i); } },
        1 => {
            if let Some(rf) = rf {
                let rg = &rf.gain[rf.cur];
                for sb in 0..coded {
                    if g[sb].n == 0 { continue; }
                    let (d, r) = (&mut g[sb], &rg[sb]);
                    let pred = if r.n > 0 { r.loc[0] } else { 0 };
                    d.loc[0] = (pred + tb.gain[10].read(b)) & 0x1F;
                    for i in 1..d.n {
                        let more = i >= r.n;
                        if d.lev[i] > d.lev[i - 1] {
                            if more {
                                d.loc[i] = d.loc[i - 1] + tb.gain[9].read(b);
                            } else if b.get1() != 0 {
                                loc_mode0(b, d, i);
                            } else {
                                d.loc[i] = r.loc[i];
                            }
                        } else {
                            let delta = tb.gain[if more { 7 } else { 10 }].read(b);
                            d.loc[i] = if more { d.loc[i - 1] + delta } else { (r.loc[i] + delta) & 0x1F };
                        }
                    }
                }
            } else {
                for x in g.iter_mut().take(coded) { loc_mode1(b, x); }
            }
        }
        2 => {
            if let Some(rf) = rf {
                let rg = &rf.gain[rf.cur];
                for sb in 0..coded {
                    if g[sb].n == 0 { continue; }
                    if g[sb].n > rg[sb].n || b.get1() != 0 { loc_mode1(b, &mut g[sb]); } else { for i in 0..g[sb].n { g[sb].loc[i] = rg[sb].loc[i]; } }
                }
            } else {
                for i in 0..g[0].n { loc_mode0(b, &mut g[0], i); }
                for sb in 1..coded {
                    if g[sb].n == 0 { continue; }
                    let p = g[sb - 1];
                    let d = &mut g[sb];
                    let pred = if p.n > 0 { p.loc[0] } else { 0 };
                    d.loc[0] = (pred + tb.gain[6].read(b)) & 0x1F;
                    for i in 1..d.n {
                        let more = i >= p.n;
                        let v = &tb.gain[(d.lev[i] > d.lev[i - 1]) as usize * 2 + more as usize + 6];
                        let delta = v.read(b);
                        d.loc[i] = if more { d.loc[i - 1] + delta } else { (p.loc[i] + delta) & 0x1F };
                    }
                }
            }
        }
        _ => {
            if let Some(rf) = rf {
                let rg = &rf.gain[rf.cur];
                for sb in 0..coded {
                    for i in 0..g[sb].n { if i >= rg[sb].n { loc_mode0(b, &mut g[sb], i); } else { g[sb].loc[i] = rg[sb].loc[i]; } }
                }
            } else {
                let delta_bits = b.get(2) + 1;
                let min = b.get(5) as i32;
                for x in g.iter_mut().take(coded) { for i in 0..x.n { x.loc[i] = min + i as i32 + b.get(delta_bits) as i32; } }
            }
        }
    }
    for x in g.iter().take(coded) {
        for i in 0..x.n {
            if x.loc[i] < 0 || x.loc[i] > 31 || (i > 0 && x.loc[i] <= x.loc[i - 1]) { return Err(()); }
        }
    }
    Ok(())
}

fn decode_gain(b: &mut Bits, u: &mut Unit, nch: usize) -> R {
    for n in 0..nch {
        let c = &mut u.ch[n];
        c.gain[c.cur] = [Gain::default(); 16];
        if b.get1() != 0 {
            let coded = b.get(4) as usize + 1;
            c.gain_sbs = if b.get1() != 0 { b.get(4) as usize + 1 } else { coded };
            gainc_npoints(b, u, n, coded)?;
            gainc_levels(b, u, n, coded)?;
            gainc_locs(b, u, n, coded)?;
            let c = &mut u.ch[n];
            let g = &mut c.gain[c.cur];
            for sb in coded..c.gain_sbs { g[sb] = g[sb - 1]; }
        } else {
            c.gain_sbs = 0;
        }
    }
    Ok(())
}

fn tones_envelope(b: &mut Bits, u: &mut Unit, n: usize, has: &[bool; 16]) {
    let bands = u.synth[u.wcur].bands;
    let (rf, c) = pair(&mut u.ch, n);
    let cur = c.cur;
    if rf.is_none() || b.get1() == 0 {
        for sb in 0..bands {
            if !has[sb] { continue; }
            let e = &mut c.tones[cur][sb].pend;
            e.has_start = b.get1() != 0;
            e.start = if e.has_start { b.get(5) as i32 } else { -1 };
            e.has_stop = b.get1() != 0;
            e.stop = if e.has_stop { b.get(5) as i32 } else { 32 };
        }
    } else {
        let rf = rf.unwrap();
        for sb in 0..bands { if has[sb] { c.tones[cur][sb].pend = rf.tones[rf.cur][sb].pend; } }
    }
}

fn tones_numwavs(b: &mut Bits, u: &mut Unit, n: usize, has: &[bool; 16]) -> R {
    let tb = tabs();
    let w = u.wcur;
    let bands = u.synth[w].bands;
    let mode = b.get(n as u32 + 1);
    let (rf, c) = pair(&mut u.ch, n);
    let cur = c.cur;
    for sb in 0..bands {
        if !has[sb] { continue; }
        c.tones[cur][sb].num = match mode {
            0 => b.get(4) as usize,
            1 => (tb.tone[1].read(b) & 0xF) as usize,
            2 => { let rf = rf.unwrap(); ((rf.tones[rf.cur][sb].num as i32 + sext(tb.tone[2].read(b) as u32, 3)) & 0xF) as usize }
            _ => { let rf = rf.unwrap(); rf.tones[rf.cur][sb].num }
        };
    }
    for sb in 0..bands {
        if !has[sb] { continue; }
        let s = &mut u.synth[w];
        let tw = &mut u.ch[n].tones[cur][sb];
        if s.index + tw.num > 48 { return Err(()); }
        tw.start = s.index;
        s.index += tw.num;
    }
    Ok(())
}

fn tones_frequency(b: &mut Bits, u: &mut Unit, n: usize, has: &[bool; 16]) {
    let tb = tabs();
    let w = u.wcur;
    let bands = u.synth[w].bands;
    let waves = &mut u.synth[w].waves;
    let (rf, c) = pair(&mut u.ch, n);
    let dst = &c.tones[c.cur];
    if rf.is_none() || b.get1() == 0 {
        for sb in 0..bands {
            if !has[sb] || dst[sb].num == 0 { continue; }
            let iw = &mut waves[dst[sb].start..dst[sb].start + dst[sb].num];
            let num = dst[sb].num;
            let dir = if num > 1 { b.get1() } else { 0 };
            if dir != 0 {
                iw[num - 1].freq = b.get(10) as i32;
                for i in (0..num - 1).rev() { let nb = log2(iw[i + 1].freq) + 1; iw[i].freq = b.get(nb) as i32; }
            } else {
                for i in 0..num {
                    if i == 0 || iw[i - 1].freq < 512 {
                        iw[i].freq = b.get(10) as i32;
                    } else {
                        let nb = log2(1023 - iw[i - 1].freq) + 1;
                        iw[i].freq = b.get(nb) as i32 + 1024 - (1 << nb);
                    }
                }
            }
        }
    } else {
        let rf = rf.unwrap();
        let rt = &rf.tones[rf.cur];
        for sb in 0..bands {
            if !has[sb] || dst[sb].num == 0 { continue; }
            for i in 0..dst[sb].num {
                let delta = sext(tb.tone[6].read(b) as u32, 8);
                let pred = if i < rt[sb].num { waves[rt[sb].start + i].freq } else if rt[sb].num > 0 { waves[rt[sb].start + rt[sb].num - 1].freq } else { 0 };
                waves[dst[sb].start + i].freq = (pred + delta) & 0x3FF;
            }
        }
    }
}

fn tones_amplitude(b: &mut Bits, u: &mut Unit, n: usize, has: &[bool; 16]) {
    let tb = tabs();
    let w = u.wcur;
    let bands = u.synth[w].bands;
    let amp_mode = u.synth[w].amp_mode;
    let waves = &mut u.synth[w].waves;
    let (rf, c) = pair(&mut u.ch, n);
    let dst = &c.tones[c.cur];
    let mut refw = [0i32; 48];
    if let Some(rf) = rf {
        let rt = &rf.tones[rf.cur];
        for sb in 0..bands {
            if !has[sb] || dst[sb].num == 0 { continue; }
            for j in 0..dst[sb].num {
                let (mut fi, mut maxdiff) = (0usize, 1024);
                for i in 0..rt[sb].num {
                    let diff = (waves[dst[sb].start + j].freq - waves[rt[sb].start + i].freq).abs();
                    if diff < maxdiff { maxdiff = diff; fi = i; }
                }
                refw[dst[sb].start + j] = if maxdiff < 8 { (fi + rt[sb].start) as i32 } else if j < rt[sb].num { (j + rt[sb].start) as i32 } else { -1 };
            }
        }
    }
    let mode = b.get(n as u32 + 1);
    for sb in 0..bands {
        if !has[sb] { continue; }
        let (s0, num) = (dst[sb].start, dst[sb].num);
        if num == 0 && mode != 3 { continue; }
        match mode {
            0 => if amp_mode { for i in 0..num { waves[s0 + i].amp_sf = b.get(6) as i32; } } else { waves[s0].amp_sf = b.get(6) as i32; },
            1 => if amp_mode { for i in 0..num { waves[s0 + i].amp_sf = tb.tone[3].read(b) + 20; } } else { waves[s0].amp_sf = tb.tone[4].read(b) + 24; },
            2 => for i in 0..num {
                let delta = sext(tb.tone[5].read(b) as u32, 5);
                let r = refw[s0 + i];
                let pred = if r >= 0 { waves[r as usize].amp_sf } else { 34 };
                waves[s0 + i].amp_sf = (pred + delta) & 0x3F;
            },
            _ => for i in 0..num {
                let r = refw[s0 + i];
                waves[s0 + i].amp_sf = if r >= 0 { waves[r as usize].amp_sf } else { 32 };
            },
        }
    }
}

fn decode_tones(b: &mut Bits, u: &mut Unit, nch: usize) -> R {
    let tb = tabs();
    for n in 0..nch { let c = &mut u.ch[n]; c.tones[c.cur] = [Waves::default(); 16]; }
    let w = u.wcur;
    u.synth[w].present = b.get1() != 0;
    if !u.synth[w].present { return Ok(()); }
    u.synth[w].waves = [Wave::default(); 48];
    u.synth[w].amp_mode = b.get1() != 0;
    if !u.synth[w].amp_mode { return Err(()); }
    let bands = tb.tone[0].read(b) + 1;
    if !(1..=16).contains(&bands) { return Err(()); }
    let s = &mut u.synth[w];
    s.bands = bands as usize;
    if nch == 2 {
        subband_flags(b, &mut s.sharing, s.bands);
        subband_flags(b, &mut s.master, s.bands);
        subband_flags(b, &mut s.invert, s.bands);
    }
    s.index = 0;
    for n in 0..nch {
        let mut has = [false; 16];
        for (i, h) in has.iter_mut().enumerate().take(u.synth[w].bands) { *h = n == 0 || u.synth[w].sharing[i] == 0; }
        tones_envelope(b, u, n, &has);
        tones_numwavs(b, u, n, &has)?;
        tones_frequency(b, u, n, &has);
        tones_amplitude(b, u, n, &has);
        let c = &u.ch[n];
        let dst = c.tones[c.cur];
        for sb in 0..u.synth[w].bands {
            if !has[sb] { continue; }
            for i in 0..dst[sb].num { u.synth[w].waves[dst[sb].start + i].phase = b.get(5) as i32; }
        }
    }
    if nch == 2 {
        for i in 0..u.synth[w].bands {
            let (c0, c1) = (u.ch[0].cur, u.ch[1].cur);
            if u.synth[w].sharing[i] != 0 { u.ch[1].tones[c1][i] = u.ch[0].tones[c0][i]; }
            if u.synth[w].master[i] != 0 {
                let a = u.ch[0].tones[c0][i];
                u.ch[0].tones[c0][i] = u.ch[1].tones[c1][i];
                u.ch[1].tones[c1][i] = a;
            }
        }
    }
    Ok(())
}

fn decode_unit(b: &mut Bits, u: &mut Unit, nch: usize) -> R {
    u.nqu = b.get(5) as usize + 1;
    if u.nqu > 28 && u.nqu < 32 { return Err(()); }
    u.mute = b.get1() != 0;
    for n in 0..nch {
        u.ch[n].wl = [0; 32];
        decode_wordlen(b, u, n)?;
    }
    let mut i = u.nqu as isize - 1;
    while i >= 0 && u.ch[0].wl[i as usize] == 0 && !(nch == 2 && u.ch[1].wl[i as usize] != 0) { i -= 1; }
    u.used = (i + 1) as usize;
    u.nsb = t::QU_TO_SUBBAND[u.nqu - 1] as usize + 1;
    u.coded_sb = if u.used > 0 { t::QU_TO_SUBBAND[u.used - 1] as usize + 1 } else { 0 };
    if u.used > 0 {
        for n in 0..nch { u.ch[n].sf = [0; 32]; decode_sf(b, u, n)?; }
        u.full_table = b.get1() != 0;
        for n in 0..nch { u.ch[n].ct = [0; 32]; decode_code_tab(b, u, n)?; }
    }
    decode_spectrum(b, u, nch);
    if nch == 2 {
        subband_flags(b, &mut u.swap, u.coded_sb);
        subband_flags(b, &mut u.negate, u.coded_sb);
    }
    for n in 0..nch { let c = &mut u.ch[n]; let cur = c.cur; subband_flags(b, &mut c.wnd[cur], u.nsb); }
    decode_gain(b, u, nch)?;
    decode_tones(b, u, nch)?;
    if b.get1() != 0 { b.skip(8); } // global noise level / table (not used by the synthesis)
    // no over-read check: a cut-off last frame decodes as far as it goes, reading zeros, as the reference decoder does
    Ok(())
}

pub struct At3p {
    blocks: Vec<u32>,
    map: &'static [usize],
    units: Vec<Box<Unit>>,
    mdct: Imdct,
    dct: Imdct,
    gc: GainComp,
    samples: [Vec<f32>; 2],
    time: [Vec<f32>; 2],
    outp: [Vec<f32>; 2],
    buf: Vec<f32>,
}

impl At3p {
    pub fn new(channels: usize) -> Result<At3p, String> {
        let (blocks, map): (Vec<u32>, &'static [usize]) = match channels {
            1 => (vec![MONO], &[0]),
            2 => (vec![STEREO], &[0, 1]),
            3 => (vec![STEREO, MONO], &[0, 1, 2]),
            4 => (vec![STEREO, MONO, MONO], &[0, 1, 2, 3]),
            6 => (vec![STEREO, MONO, STEREO, MONO], &[0, 1, 2, 4, 5, 3]),
            7 => (vec![STEREO, MONO, STEREO, MONO, MONO], &[0, 1, 2, 4, 5, 6, 3]),
            8 => (vec![STEREO, MONO, STEREO, STEREO, MONO], &[0, 1, 2, 4, 5, 6, 7, 3]),
            _ => return Err(format!("unsupported ATRAC3plus channel count {channels}")),
        };
        tabs();
        let units = blocks.iter().map(|_| Box::new(Unit {
            kind: 0, nqu: 0, nsb: 0, used: 0, coded_sb: 0, mute: false, full_table: false, swap: [0; 16], negate: [0; 16],
            ch: [Chan::new(0), Chan::new(1)], synth: [Synth::default(); 2], wcur: 0,
            ipqf: [Ipqf { b1: [[0.0; 8]; 24], b2: [[0.0; 8]; 24], pos: 0 }, Ipqf { b1: [[0.0; 8]; 24], b2: [[0.0; 8]; 24], pos: 0 }],
            prev: [vec![0.0; FRAME], vec![0.0; FRAME]],
        })).collect();
        Ok(At3p {
            blocks, map, units,
            mdct: Imdct::new(128, -1.0), dct: Imdct::new(16, 32.0 / 32768.0), gc: GainComp::new(6, 2),
            samples: [vec![0.0; FRAME], vec![0.0; FRAME]], time: [vec![0.0; FRAME], vec![0.0; FRAME]], outp: [vec![0.0; FRAME], vec![0.0; FRAME]],
            buf: vec![0.0; 256],
        })
    }

    fn residual(&mut self, ui: usize, nch: usize) {
        let u = &self.units[ui];
        if u.mute { for s in self.samples.iter_mut().take(nch) { s.fill(0.0); } return; }
        let mut rng = 0i32;
        for qu in 0..u.used { rng += u.ch[0].sf[qu] + u.ch[1].sf[qu]; }
        let mut sb_rng = [0i32; 16];
        for r in sb_rng.iter_mut().take(u.coded_sb) { *r = rng & 0x3FC; rng += 128; }
        for n in 0..nch {
            let out = &mut self.samples[n];
            out.fill(0.0);
            let c = &u.ch[n];
            for qu in 0..u.used {
                let (p0, p1) = (t::QU_TO_SPEC_POS[qu] as usize, t::QU_TO_SPEC_POS[qu + 1] as usize);
                if c.wl[qu] > 0 {
                    let q = t::SF_TAB[c.sf[qu] as usize & 63] * t::MANT_TAB[c.wl[qu] as usize & 7];
                    for i in p0..p1 { out[i] = c.spec[i] as f32 * q; }
                }
            }
            for sb in 0..u.coded_sb { power_comp(u, n, out, sb_rng[sb], sb); }
        }
        if u.kind == STEREO {
            let (a, b) = self.samples.split_at_mut(1);
            for sb in 0..u.coded_sb {
                let r = sb * SB_SAMPLES..(sb + 1) * SB_SAMPLES;
                if u.swap[sb] != 0 { a[0][r.clone()].swap_with_slice(&mut b[0][r.clone()]); }
                if u.negate[sb] != 0 { for v in &mut b[0][r] { *v = -*v; } }
            }
        }
    }

    fn reconstruct(&mut self, ui: usize, nch: usize) {
        let tb = tabs();
        let u = &mut self.units[ui];
        for n in 0..nch {
            let c = &u.ch[n];
            let (cur, prv) = (c.cur, c.cur ^ 1);
            for sb in 0..u.nsb {
                let x = &mut self.samples[n][sb * SB_SAMPLES..(sb + 1) * SB_SAMPLES];
                if sb & 1 != 0 { x.reverse(); }
                self.mdct.full(x, &mut self.buf);
                let o = &mut self.buf;
                if c.wnd[prv][sb] != 0 {
                    o[..32].fill(0.0);
                    for i in 0..64 { o[32 + i] *= tb.sine64[i]; }
                } else {
                    for i in 0..128 { o[i] *= tb.sine128[i]; }
                }
                if c.wnd[cur][sb] != 0 {
                    for i in 0..64 { o[160 + i] *= tb.sine64[63 - i]; }
                    o[224..].fill(0.0);
                } else {
                    for i in 0..128 { o[128 + i] *= tb.sine128[127 - i]; }
                }
                let r = sb * SB_SAMPLES..(sb + 1) * SB_SAMPLES;
                self.gc.apply(&self.buf, &mut u.prev[n][r.clone()], &c.gain[prv][sb], &c.gain[cur][sb], SB_SAMPLES, &mut self.time[n][r]);
            }
            u.prev[n][u.nsb * SB_SAMPLES..].fill(0.0);
            self.time[n][u.nsb * SB_SAMPLES..].fill(0.0);
            if u.synth[u.wcur].present || u.synth[u.wcur ^ 1].present {
                for sb in 0..u.nsb {
                    if u.ch[n].tones[cur][sb].num > 0 || u.ch[n].tones[prv][sb].num > 0 {
                        generate_tones(u, n, sb, &mut self.time[n][sb * SB_SAMPLES..(sb + 1) * SB_SAMPLES]);
                    }
                }
            }
            ipqf(&mut self.dct, &mut u.ipqf[n], &self.time[n], &mut self.outp[n]);
        }
        for n in 0..nch { u.ch[n].cur ^= 1; }
        u.wcur ^= 1;
    }
}

fn power_comp(u: &Unit, n: usize, sp: &mut [f32], rng: i32, sb: usize) {
    let swap = (u.kind == STEREO && u.swap[sb] != 0) as usize;
    let pc = &u.ch[n ^ swap];
    let grp = t::SUBBAND_TO_POWGRP[sb] as usize;
    if pc.power[grp] == POWER_COMP_OFF { return; }
    let mut noise = [0f32; SB_SAMPLES];
    for (i, v) in noise.iter_mut().enumerate() { *v = t::NOISE_TAB[(rng as usize + i) & 0x3FF]; }
    let (g1, g2) = (&pc.gain[pc.cur][sb], &pc.gain[pc.cur ^ 1][sb]);
    let gain_lev = if g1.n > 0 { 6 - g1.lev[0] } else { 0 };
    let mut gcv = 0i32;
    for i in 0..g2.n { gcv = gcv.max(gain_lev - (g2.lev[i] - 6)); }
    for i in 0..g1.n { gcv = gcv.max(6 - g1.lev[i]); }
    let grp_lev = t::PWC_LEVS[(pc.power[grp] & 15) as usize] / (1u32 << gcv.clamp(0, 31)) as f32;
    let c = &u.ch[n];
    let q0 = t::SUBBAND_TO_QU[sb] as usize + if sb == 0 { 2 } else { 0 };
    for qu in q0..t::SUBBAND_TO_QU[sb + 1] as usize {
        if c.wl[qu] <= 0 { continue; }
        let wl = (c.wl[qu] & 7) as usize;
        let lev = t::SF_TAB[c.sf[qu] as usize & 63] * t::MANT_TAB[wl] / (1 << wl) as f32 * grp_lev;
        let p0 = t::QU_TO_SPEC_POS[qu] as usize;
        let nsp = t::QU_TO_SPEC_POS[qu + 1] as usize - p0;
        for i in 0..nsp { sp[p0 + i] += noise[i] * lev; }
    }
}

fn waves_synth(s: &Synth, w: &Waves, env: &Env, invert: bool, reg: i32, out: &mut [f32; 128]) {
    let tb = tabs();
    for wp in &s.waves[w.start..(w.start + w.num).min(48)] {
        let amp = tb.amp_sf[(wp.amp_sf & 63) as usize] as f64 * if !s.amp_mode { ((wp.amp_idx + 1) as f32 / 15.13) as f64 } else { 1.0 };
        let inc = wp.freq;
        let mut pos = (((wp.phase & 0x1F) << 6) - (reg ^ 128) * inc) & 2047;
        for o in out.iter_mut() {
            *o = (*o as f64 + tb.sine[pos as usize] as f64 * amp) as f32;
            pos = (pos + inc) & 2047;
        }
    }
    if invert { for o in out.iter_mut() { *o *= -1.0; } }
    if env.has_start {
        let pos = (env.start << 2) - reg;
        if pos > 0 && pos <= 128 {
            let p = pos as usize;
            out[..p].fill(0.0);
            if !env.has_stop || env.start != env.stop {
                for (k, h) in [0usize, 32, 64, 96].iter().enumerate() { if p + k < 128 { out[p + k] *= tb.hann[*h]; } }
            }
        }
    }
    if env.has_stop {
        let pos = ((env.stop + 1) << 2) - reg;
        if pos > 0 && pos <= 128 {
            let p = pos as usize;
            for (k, h) in [96usize, 64, 32, 0].iter().enumerate() { if p + k >= 4 { out[p + k - 4] *= tb.hann[*h]; } }
            out[p..].fill(0.0);
        }
    }
}

fn generate_tones(u: &mut Unit, n: usize, sb: usize, out: &mut [f32]) {
    let tb = tabs();
    let c = &mut u.ch[n];
    let (cur, prv) = (c.cur, c.cur ^ 1);
    let now = c.tones[prv][sb];
    let mut next = c.tones[cur][sb];
    if next.pend.has_start && next.pend.start < next.pend.stop {
        next.curr.has_start = true;
        next.curr.start = next.pend.start + 32;
    } else if now.pend.has_start {
        next.curr.has_start = true;
        next.curr.start = now.pend.start;
    } else {
        next.curr.has_start = false;
        next.curr.start = 0;
    }
    if now.pend.has_stop && now.pend.stop >= next.curr.start {
        next.curr.has_stop = true;
        next.curr.stop = now.pend.stop;
    } else if next.pend.has_stop {
        next.curr.has_stop = true;
        next.curr.stop = next.pend.stop + 32;
    } else {
        next.curr.has_stop = false;
        next.curr.stop = 64;
    }
    c.tones[cur][sb] = next;
    let reg1 = now.curr.stop >= 32;
    let reg2 = next.curr.start < 32;
    let (mut w1, mut w2) = ([0f32; 128], [0f32; 128]);
    let (sp, sc) = (&u.synth[u.wcur ^ 1], &u.synth[u.wcur]);
    if now.num > 0 && reg1 { waves_synth(sp, &now, &now.curr, sp.invert[sb] as usize & n != 0, 128, &mut w1); }
    if next.num > 0 && reg2 { waves_synth(sc, &next, &next.curr, sc.invert[sb] as usize & n != 0, 0, &mut w2); }
    if now.num > 0 && next.num > 0 && reg1 && reg2 {
        for i in 0..128 { w1[i] *= tb.hann[128 + i]; w2[i] *= tb.hann[i]; }
    } else {
        if now.num > 0 && !now.curr.has_stop { for i in 0..128 { w1[i] *= tb.hann[128 + i]; } }
        if next.num > 0 && !next.curr.has_start { for i in 0..128 { w2[i] *= tb.hann[i]; } }
    }
    for i in 0..128 { out[i] += w1[i] + w2[i]; }
}

const MOD23: [usize; 26] = [23, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 0];

fn ipqf(dct: &mut Imdct, h: &mut Ipqf, inp: &[f32], out: &mut [f32]) {
    out.fill(0.0);
    let (mut x, mut y) = ([0f32; 16], [0f32; 16]);
    for s in 0..SB_SAMPLES {
        for sb in 0..SUBBANDS { x[sb] = inp[sb * SB_SAMPLES + s]; }
        dct.half(&x, &mut y);
        for i in 0..8 { h.b1[h.pos][i] = y[i + 8]; h.b2[h.pos][i] = y[7 - i]; }
        let (mut now, mut next) = (h.pos, MOD23[h.pos + 2]);
        let o = &mut out[s * 16..s * 16 + 16];
        for tt in 0..12 {
            let (c1, c2) = (&t::IPQF_COEFFS1[tt * 16..tt * 16 + 16], &t::IPQF_COEFFS2[tt * 16..tt * 16 + 16]);
            for i in 0..8 {
                o[i] += h.b1[now][i] * c1[i] + h.b2[next][i] * c2[i];
                o[i + 8] += h.b1[now][7 - i] * c1[i + 8] + h.b2[next][7 - i] * c2[i + 8];
            }
            now = MOD23[next + 2];
            next = MOD23[now + 2];
        }
        h.pos = MOD23[h.pos];
    }
}

impl Codec for At3p {
    fn decode(&mut self, pkt: &[u8], out: &mut [Vec<f32>]) -> bool {
        let mut b = Bits::new(pkt);
        if b.get1() != 0 { return false; }
        let (mut blk, mut oc) = (0usize, 0usize);
        while b.left() >= 2 {
            let id = b.get(2);
            if id == 3 { break; }
            if id == 2 || blk >= self.blocks.len() || self.blocks[blk] != id { return false; }
            let nch = id as usize + 1;
            self.units[blk].kind = id;
            if decode_unit(&mut b, &mut self.units[blk], nch).is_err() { return false; }
            self.residual(blk, nch);
            self.reconstruct(blk, nch);
            for i in 0..nch { out[self.map[oc + i]][..FRAME].copy_from_slice(&self.outp[i]); }
            blk += 1;
            oc += nch;
        }
        blk == self.blocks.len()
    }
}

#[cfg(test)]
impl At3p {
    /// The bit range of a frame's first channel unit (its 2-bit id included), parsed as `decode` would.
    pub fn first_unit_bits(&mut self, pkt: &[u8]) -> Option<(usize, usize)> {
        let mut b = Bits::new(pkt);
        if b.get1() != 0 { return None; }
        let id = b.get(2);
        if id >= 2 || self.blocks[0] != id { return None; }
        self.units[0].kind = id;
        decode_unit(&mut b, &mut self.units[0], id as usize + 1).ok()?;
        Some((1, b.pos()))
    }
}
