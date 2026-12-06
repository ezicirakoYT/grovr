//! ATRAC3 (MiniDisc LP2/LP4, PSP/PS3 .at3, OpenMG). A frame codes 1024 samples per channel: a QMF tree makes
//! four 256-sample bands, each an MDCT (odd bands spectrally reversed) with gain control; the spectrum comes as
//! up to 32 subbands of VLC/CLC mantissas plus tonal components. Joint stereo sends a pair as one sound unit
//! forwards and the second one backwards, with a matrixing selector per band and channel weighting.
use super::dsp::{iqmf_in, iqmf_out, sf_table, Bits, Gain, GainComp, Imdct, Vlc};
use super::Codec;

const HUFFTABS: [[u8; 2]; 139] = [
    [31, 1], [32, 3], [33, 3], [34, 4], [35, 4], [36, 5], [37, 5], [38, 5], [39, 5],
    [31, 1], [32, 3], [30, 3], [33, 3], [29, 3],
    [31, 1], [32, 3], [30, 3], [33, 4], [29, 4], [34, 4], [28, 4],
    [31, 1], [32, 3], [30, 3], [33, 4], [29, 4], [34, 5], [28, 5], [35, 5], [27, 5],
    [31, 2], [32, 3], [30, 3], [33, 4], [29, 4], [34, 4], [28, 4], [38, 4], [24, 4], [35, 5], [27, 5], [36, 6], [26, 6], [37, 6], [25, 6],
    [31, 3], [32, 4], [30, 4], [33, 4], [29, 4], [34, 4], [28, 4], [46, 4], [16, 4], [35, 5], [27, 5], [36, 5], [26, 5], [37, 5], [25, 5],
    [38, 6], [24, 6], [39, 6], [23, 6], [40, 6], [22, 6], [41, 6], [21, 6], [42, 7], [20, 7], [43, 7], [19, 7], [44, 7], [18, 7], [45, 7], [17, 7],
    [31, 3], [62, 4], [0, 4], [32, 5], [30, 5], [33, 5], [29, 5], [34, 5], [28, 5], [35, 5], [27, 5], [36, 5], [26, 5], [37, 6], [25, 6], [38, 6],
    [24, 6], [39, 6], [23, 6], [40, 6], [22, 6], [41, 6], [21, 6], [42, 6], [20, 6], [43, 6], [19, 6], [44, 6], [18, 6], [45, 7], [17, 7], [46, 7],
    [16, 7], [47, 7], [15, 7], [48, 7], [14, 7], [49, 7], [13, 7], [50, 7], [12, 7], [51, 7], [11, 7], [52, 8], [10, 8], [53, 8], [9, 8], [54, 8],
    [8, 8], [55, 8], [7, 8], [56, 8], [6, 8], [57, 8], [5, 8], [58, 8], [4, 8], [59, 8], [3, 8], [60, 8], [2, 8], [61, 8], [1, 8],
];
const HUFF_SIZES: [usize; 7] = [9, 5, 7, 9, 15, 31, 63];
const CLC_LENGTH: [u32; 8] = [0, 4, 3, 3, 4, 4, 5, 6];
const MANTISSA_CLC: [i32; 4] = [0, 1, -2, -1];
const MANTISSA_VLC: [i32; 18] = [0, 0, 0, 1, 0, -1, 1, 0, -1, 0, 1, 1, 1, -1, -1, 1, -1, -1];
const INV_MAX_QUANT: [f32; 8] = [0.0, 1.0 / 1.5, 1.0 / 2.5, 1.0 / 3.5, 1.0 / 4.5, 1.0 / 7.5, 1.0 / 15.5, 1.0 / 31.5];
const SUBBAND_TAB: [usize; 33] = [
    0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176,
    192, 224, 256, 288, 320, 352, 384, 416, 448, 480, 512, 576, 640, 704, 768, 896, 1024,
];
const MATRIX_COEFFS: [f32; 8] = [0.0, 2.0, 2.0, 2.0, 0.0, 0.0, 1.0, 1.0];

fn vlcs() -> &'static [Vlc; 7] {
    static T: std::sync::OnceLock<[Vlc; 7]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut at = 0;
        std::array::from_fn(|i| {
            let e = &HUFFTABS[at..at + HUFF_SIZES[i]];
            at += HUFF_SIZES[i];
            let lens: Vec<u8> = e.iter().map(|x| x[1]).collect();
            let syms: Vec<i32> = e.iter().map(|x| x[0] as i32 - 31).collect();
            Vlc::from_lengths(&lens, &syms)
        })
    })
}

fn window() -> &'static [f32; 512] {
    static T: std::sync::OnceLock<[f32; 512]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut w = [0f32; 512];
        for i in 0..128 {
            let j = 255 - i;
            let wi = (((i as f64 + 0.5) / 256.0 - 0.5) * std::f64::consts::PI).sin() as f32 + 1.0;
            let wj = (((j as f64 + 0.5) / 256.0 - 0.5) * std::f64::consts::PI).sin() as f32 + 1.0;
            let s = 0.5 * (wi * wi + wj * wj);
            w[i] = wi / s; w[511 - i] = wi / s;
            w[j] = wj / s; w[511 - j] = wj / s;
        }
        w
    })
}

#[derive(Clone, Copy, Default)]
struct Tonal { pos: usize, n: usize, coef: [f32; 8] }

struct Unit {
    prev: Vec<f32>,
    gain: [[Gain; 4]; 2],
    gsw: usize,
    spec: Vec<f32>,
    tonal: Vec<Tonal>,
    d1: [f32; 46], d2: [f32; 46], d3: [f32; 46],
}

pub struct At3 {
    joint: bool,
    block: usize,
    units: Vec<Unit>,
    mtx_prev: Vec<[usize; 4]>, mtx_now: Vec<[usize; 4]>, mtx_next: Vec<[usize; 4]>,
    wdelay: Vec<[u32; 6]>,
    mdct: Imdct, gc: GainComp,
    buf: Vec<f32>, rev: Vec<u8>, tmp: Vec<f32>, outp: Vec<Vec<f32>>,
}

/// Mantissas of one subband / tonal component (num_codes values) into m.
fn mantissas(b: &mut Bits, sel: usize, clc: bool, m: &mut [i32], num_codes: usize) -> bool {
    let n = if sel == 1 { num_codes / 2 } else { num_codes };
    if clc {
        let nb = CLC_LENGTH[sel];
        if sel > 1 {
            for v in m.iter_mut().take(n) { *v = if nb != 0 { b.sget(nb) } else { 0 }; }
        } else {
            for i in 0..n {
                let code = if nb != 0 { b.get(nb) as usize } else { 0 };
                m[2 * i] = MANTISSA_CLC[code >> 2];
                m[2 * i + 1] = MANTISSA_CLC[code & 3];
            }
        }
    } else {
        let v = &vlcs()[sel - 1];
        if sel != 1 {
            for x in m.iter_mut().take(n) { *x = v.read(b); }
        } else {
            for i in 0..n {
                let s = v.read(b);
                if !(0..9).contains(&s) { return false; }
                m[2 * i] = MANTISSA_VLC[s as usize * 2];
                m[2 * i + 1] = MANTISSA_VLC[s as usize * 2 + 1];
            }
        }
    }
    true
}

impl At3 {
    pub fn new(channels: usize, block: usize, joint: bool) -> At3 {
        let pairs = channels.div_ceil(2).max(1);
        At3 {
            joint, block,
            units: (0..channels).map(|_| Unit { prev: vec![0.0; 1024], gain: [[Gain::default(); 4]; 2], gsw: 0, spec: vec![0.0; 1024], tonal: Vec::new(), d1: [0.0; 46], d2: [0.0; 46], d3: [0.0; 46] }).collect(),
            mtx_prev: vec![[3; 4]; pairs], mtx_now: vec![[3; 4]; pairs], mtx_next: vec![[3; 4]; pairs],
            wdelay: vec![[0, 7, 0, 7, 0, 7]; pairs],
            mdct: Imdct::new(256, 1.0 / 32768.0), gc: GainComp::new(4, 3),
            buf: vec![0.0; 512], rev: Vec::new(), tmp: Vec::new(), outp: vec![vec![0.0; 1024]; channels],
        }
    }

    /// One channel sound unit into out[0..1024] (before the QMF).
    fn sound_unit(&mut self, b: &mut Bits, u: usize, js_second: bool, out: &mut [f32]) -> bool {
        if js_second { if b.get(2) != 3 { return false; } } else if b.get(6) != 0x28 { return false; }
        let unit = &mut self.units[u];
        let bands_coded = b.get(2) as usize;
        // gain control for the next frame's overlap
        let g2 = 1 - unit.gsw;
        for band in 0..4 {
            let g = &mut unit.gain[g2][band];
            g.n = 0;
            if band > bands_coded { continue; }
            g.n = b.get(3) as usize;
            for j in 0..g.n {
                g.lev[j] = b.get(4) as i32;
                g.loc[j] = b.get(5) as i32;
                if j > 0 && g.loc[j] <= g.loc[j - 1] { return false; }
            }
        }
        // tonal components
        unit.tonal.clear();
        let ncomp = b.get(5);
        if ncomp > 0 {
            let sel_mode = b.get(2);
            if sel_mode == 2 { return false; }
            let mut clc = sel_mode & 1 != 0;
            for _ in 0..ncomp {
                let mut flags = [false; 4];
                for f in flags.iter_mut().take(bands_coded + 1) { *f = b.get1() != 0; }
                let per = b.get(3) as usize;
                let qsi = b.get(3) as usize;
                if qsi <= 1 { return false; }
                if sel_mode == 3 { clc = b.get1() != 0; }
                for bb in 0..(bands_coded + 1) * 4 {
                    if !flags[bb >> 2] { continue; }
                    let coded = b.get(3);
                    for _ in 0..coded {
                        let sfi = b.get(6) as usize;
                        if unit.tonal.len() >= 64 { return false; }
                        let pos = bb * 64 + b.get(6) as usize;
                        let n = (per + 1).min(1024 - pos);
                        let sf = sf_table()[sfi] * INV_MAX_QUANT[qsi];
                        let mut m = [0i32; 8];
                        if !mantissas(b, qsi, clc, &mut m, n) { return false; }
                        let mut t = Tonal { pos, n, coef: [0.0; 8] };
                        for k in 0..n { t.coef[k] = m[k] as f32 * sf; }
                        unit.tonal.push(t);
                    }
                }
            }
        }
        // spectrum
        let nsub = b.get(5) as usize;
        let clc = b.get1() != 0;
        let mut sel = [0usize; 32];
        let mut sfi = [0usize; 32];
        for s in sel.iter_mut().take(nsub + 1) { *s = b.get(3) as usize; }
        for i in 0..=nsub { if sel[i] != 0 { sfi[i] = b.get(6) as usize; } }
        let mut m = [0i32; 128];
        for i in 0..=nsub {
            let (first, last) = (SUBBAND_TAB[i], SUBBAND_TAB[i + 1]);
            if sel[i] != 0 {
                if !mantissas(b, sel[i], clc, &mut m, last - first) { return false; }
                let sf = sf_table()[sfi[i]] * INV_MAX_QUANT[sel[i]];
                for (j, k) in (first..last).enumerate() { unit.spec[k] = m[j] as f32 * sf; }
            } else {
                unit.spec[first..last].fill(0.0);
            }
        }
        unit.spec[SUBBAND_TAB[nsub + 1]..].fill(0.0);
        let mut last_tonal: isize = -1;
        for t in &unit.tonal {
            last_tonal = last_tonal.max((t.pos + t.n) as isize);
            for k in 0..t.n { unit.spec[t.pos + k] += t.coef[k]; }
        }
        let mut nbands = if old_bands() { SUBBAND_TAB[nsub].saturating_sub(1) >> 8 } else { (SUBBAND_TAB[nsub + 1] - 1) >> 8 };
        if last_tonal >= 0 { nbands = nbands.max((last_tonal as usize + 256) >> 8); }
        // IMDCT + window, gain compensation and overlap per band
        let win = window();
        for band in 0..4 {
            if band <= nbands {
                let x = &mut unit.spec[band * 256..band * 256 + 256];
                if band & 1 != 0 { x.reverse(); }
                self.mdct.full(x, &mut self.buf);
                for (v, w) in self.buf.iter_mut().zip(win.iter()) { *v *= w; }
            } else {
                self.buf.fill(0.0);
            }
            let (now, next) = (unit.gain[unit.gsw][band], unit.gain[g2][band]);
            self.gc.apply(&self.buf, &mut unit.prev[band * 256..band * 256 + 256], &now, &next, 256, &mut out[band * 256..band * 256 + 256]);
        }
        unit.gsw ^= 1;
        !b.over()
    }

    fn frame(&mut self, data: &[u8]) -> bool {
        let chans = self.units.len();
        let mut outp = std::mem::take(&mut self.outp);
        let ok = self.frame_into(data, chans, &mut outp);
        self.outp = outp;
        ok
    }

    fn frame_into(&mut self, data: &[u8], chans: usize, outp: &mut [Vec<f32>]) -> bool {
        if self.joint {
            let jsb = (self.block / chans) * 2;
            for ch in (0..chans).step_by(2) {
                let pair = ch / 2;
                let Some(js) = data.get(pair * jsb..pair * jsb + jsb) else { return false };
                let mut b = Bits::new(js);
                if !self.sound_unit(&mut b, ch, false, &mut outp[ch]) { return false; }
                // the second unit is stored back to front, after a run of 0xF8 sync bytes
                self.rev.clear();
                self.rev.extend(js.iter().rev());
                let mut p = 0usize;
                let mut i = 4usize;
                while self.rev.get(p) == Some(&0xF8) {
                    if i >= jsb { return false; }
                    i += 1;
                    p += 1;
                }
                let rev = std::mem::take(&mut self.rev);
                let mut b = Bits::new(&rev[p..]);
                let wd = &mut self.wdelay[pair];
                wd.copy_within(2..6, 0);
                wd[4] = b.get1();
                wd[5] = b.get(3);
                for i in 0..4 {
                    self.mtx_prev[pair][i] = self.mtx_now[pair][i];
                    self.mtx_now[pair][i] = self.mtx_next[pair][i];
                    self.mtx_next[pair][i] = b.get(2) as usize;
                }
                let (a, rest) = outp[ch..].split_at_mut(1);
                let ok = self.sound_unit(&mut b, ch + 1, true, &mut rest[0]);
                self.rev = rev;
                if !ok { return false; }
                reverse_matrixing(&mut a[0], &mut rest[0], &self.mtx_prev[pair], &self.mtx_now[pair]);
                channel_weighting(&mut a[0], &mut rest[0], &self.wdelay[pair]);
            }
        } else {
            let per = self.block / chans;
            for (i, o) in outp.iter_mut().enumerate().take(chans) {
                let Some(su) = data.get(i * per..i * per + per) else { return false };
                let mut b = Bits::new(su);
                if !self.sound_unit(&mut b, i, false, o) { return false; }
            }
        }
        // QMF synthesis: (0, 1) and (3, 2), then the two halves
        for (u, o) in self.units.iter_mut().zip(outp.iter_mut()) {
            iqmf_in(&o[0..256], &o[256..512], 256, &mut u.d1, &mut self.tmp);
            iqmf_out(&self.tmp, 256, &mut o[0..512]);
            iqmf_in(&o[768..1024], &o[512..768], 256, &mut u.d2, &mut self.tmp);
            iqmf_out(&self.tmp, 256, &mut o[512..1024]);
            iqmf_in(&o[0..512], &o[512..1024], 512, &mut u.d3, &mut self.tmp);
            iqmf_out(&self.tmp, 512, &mut o[0..1024]);
        }
        true
    }
}

fn interp(old: f32, new: f32, n: usize) -> f64 { old as f64 + n as f64 * 0.125 * (new as f64 - old as f64) }

fn reverse_matrixing(su1: &mut [f32], su2: &mut [f32], prev: &[usize; 4], now: &[usize; 4]) {
    for (i, band) in (0..1024).step_by(256).enumerate() {
        let (s1, s2) = (prev[i], now[i]);
        let mut n = band;
        if s1 != s2 {
            let (m1l, m1r, m2l, m2r) = (MATRIX_COEFFS[s1 * 2], MATRIX_COEFFS[s1 * 2 + 1], MATRIX_COEFFS[s2 * 2], MATRIX_COEFFS[s2 * 2 + 1]);
            while n < band + 8 {
                let (c1, c2) = (su1[n] as f64, su2[n] as f64);
                let v = (c1 * interp(m1l, m2l, n - band) + c2 * interp(m1r, m2r, n - band)) as f32;
                su1[n] = v;
                su2[n] = (c1 * 2.0 - v as f64) as f32;
                n += 1;
            }
        }
        match s2 {
            0 => while n < band + 256 { let (c1, c2) = (su1[n], su2[n]); su1[n] = c2 * 2.0; su2[n] = (c1 - c2) * 2.0; n += 1; },
            1 => while n < band + 256 { let (c1, c2) = (su1[n], su2[n]); su1[n] = (c1 + c2) * 2.0; su2[n] = c2 * -2.0; n += 1; },
            _ => while n < band + 256 { let (c1, c2) = (su1[n], su2[n]); su1[n] = c1 + c2; su2[n] = c1 - c2; n += 1; },
        }
    }
}

fn weights(index: u32, flag: u32) -> [f32; 2] {
    if index == 7 { return [1.0, 1.0]; }
    let a = ((index & 7) as f64 / 7.0) as f32;
    let b = ((2.0 - a * a) as f64).sqrt() as f32;
    if flag != 0 { [b, a] } else { [a, b] }
}

fn channel_weighting(su1: &mut [f32], su2: &mut [f32], p: &[u32; 6]) {
    if p[1] == 7 && p[3] == 7 { return; }
    let w = [weights(p[1], p[0]), weights(p[3], p[2])];
    for band in (256..1024).step_by(256) {
        for n in band..band + 8 {
            su1[n] = (su1[n] as f64 * interp(w[0][0], w[0][1], n - band)) as f32;
            su2[n] = (su2[n] as f64 * interp(w[1][0], w[1][1], n - band)) as f32;
        }
        for n in band + 8..band + 256 {
            su1[n] *= w[1][0];
            su2[n] *= w[1][1];
        }
    }
}

impl Codec for At3 {
    fn decode(&mut self, pkt: &[u8], out: &mut [Vec<f32>]) -> bool {
        if pkt.len() < self.block || !self.frame(pkt) { return false; }
        for (o, s) in out.iter_mut().zip(&self.outp) { o[..1024].copy_from_slice(s); }
        true
    }
}

/// FFmpeg before its 2025 band-count fix left the last coded subband out of the band count (tests only: to
/// show that everything else matches that release exactly).
#[cfg(test)]
pub static OLD_BANDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[inline]
fn old_bands() -> bool {
    #[cfg(test)]
    { OLD_BANDS.load(std::sync::atomic::Ordering::Relaxed) }
    #[cfg(not(test))]
    { false }
}
