//! CELT's inverse MDCT (libopus mdct.c clt_mdct_backward, float build) on top of a mixed-radix complex FFT that
//! follows kiss_fft.c (opus_fft_impl with the radix 2/3/4/5 butterflies, factor order and bit-reverse tables of
//! the 480/240/120/60-point FFTs of the 48 kHz mode).

#[derive(Clone, Copy, Default, Debug)]
pub struct Cpx {
    pub r: f32,
    pub i: f32,
}

#[inline(always)]
fn cmul(a: Cpx, b: Cpx) -> Cpx { Cpx { r: a.r * b.r - a.i * b.i, i: a.r * b.i + a.i * b.r } }
#[inline(always)]
fn cadd(a: Cpx, b: Cpx) -> Cpx { Cpx { r: a.r + b.r, i: a.i + b.i } }
#[inline(always)]
fn csub(a: Cpx, b: Cpx) -> Cpx { Cpx { r: a.r - b.r, i: a.i - b.i } }

/// One butterfly pass of opus_fft_impl, with its twiddles gathered contiguously (same values as kiss_fft's strided
/// st->twiddles[k*u*fstride] reads).
struct Stage {
    p: usize,
    m: usize,
    n: usize,
    mm: usize,
    tw: Vec<[Cpx; 4]>,
    ya: Cpx,
    yb: Cpx,
}

struct FftState {
    nfft: usize,
    bitrev: Vec<u16>,
    stages: Vec<Stage>,
}

fn kf_factor(mut n: usize, facbuf: &mut [usize; 16]) -> usize {
    let mut p = 4usize;
    let mut stages = 0usize;
    let nbak = n;
    loop {
        while n % p != 0 {
            p = match p { 4 => 2, 2 => 3, _ => p + 2 };
            if p > 32000 || p * p > n { p = n; }
        }
        n /= p;
        facbuf[2 * stages] = p;
        if p == 2 && stages > 1 {
            facbuf[2 * stages] = 4;
            facbuf[2] = 2;
        }
        stages += 1;
        if n <= 1 { break; }
    }
    n = nbak;
    for i in 0..stages / 2 {
        facbuf.swap(2 * i, 2 * (stages - i - 1));
    }
    for i in 0..stages {
        n /= facbuf[2 * i];
        facbuf[2 * i + 1] = n;
    }
    stages
}

fn compute_bitrev(fout: usize, f: &mut [u16], fpos: usize, fstride: usize, factors: &[usize]) {
    let p = factors[0];
    let m = factors[1];
    let mut fpos = fpos;
    let mut fout = fout;
    if m == 1 {
        for j in 0..p {
            f[fpos] = (fout + j) as u16;
            fpos += fstride;
        }
    } else {
        for _ in 0..p {
            compute_bitrev(fout, f, fpos, fstride * p, &factors[2..]);
            fpos += fstride;
            fout += m;
        }
    }
}

pub struct Mdct {
    trig: Vec<f32>,
    trig_off: [usize; 4],
    ffts: Vec<FftState>,
}

const MDCT_N: usize = 1920;

impl Mdct {
    pub fn new() -> Self {
        let base = MDCT_N / 4; // 480
        let pi = 3.14159265358979323846264338327f64;
        let twiddles: Vec<Cpx> = (0..base)
            .map(|i| {
                let phase = (-2.0 * pi / base as f64) * i as f64;
                Cpx { r: phase.cos() as f32, i: phase.sin() as f32 }
            })
            .collect();
        let mut ffts = Vec::new();
        for shift in 0..4 {
            let nfft = base >> shift;
            let mut factors = [0usize; 16];
            kf_factor(nfft, &mut factors);
            let mut bitrev = vec![0u16; nfft];
            compute_bitrev(0, &mut bitrev, 0, 1, &factors);
            // opus_fft_impl's stage order and parameters
            let mut fstride = [0usize; 9];
            fstride[0] = 1;
            let mut l = 0usize;
            loop {
                let p = factors[2 * l];
                let m = factors[2 * l + 1];
                fstride[l + 1] = fstride[l] * p;
                l += 1;
                if m == 1 { break; }
            }
            let mut stages = Vec::new();
            let mut m = factors[2 * l - 1];
            for i in (0..l).rev() {
                let m2 = if i != 0 { factors[2 * i - 1] } else { 1 };
                let p = factors[2 * i];
                let fs = fstride[i] << shift;
                let tw_at = |k: usize| if k < base { twiddles[k] } else { Cpx::default() };
                let tw: Vec<[Cpx; 4]> = (0..m).map(|u| [tw_at(u * fs), tw_at(2 * u * fs), tw_at(3 * u * fs), tw_at(4 * u * fs)]).collect();
                stages.push(Stage { p, m, n: fstride[i], mm: m2, tw, ya: tw_at(fs * m), yb: tw_at(fs * 2 * m) });
                m = m2;
            }
            ffts.push(FftState { nfft, bitrev, stages });
        }
        let mut trig = Vec::with_capacity(1800);
        let mut trig_off = [0usize; 4];
        let mut n = MDCT_N;
        for shift in 0..4 {
            trig_off[shift] = trig.len();
            let n2 = n / 2;
            for i in 0..n2 {
                trig.push((2.0 * std::f64::consts::PI * (i as f64 + 0.125) / n as f64).cos() as f32);
            }
            n >>= 1;
        }
        Mdct { trig, trig_off, ffts }
    }

    fn fft_impl(&self, st: &FftState, fout: &mut [Cpx]) {
        for sg in &st.stages {
            match sg.p {
                2 => kf_bfly2(fout, sg.n),
                4 => kf_bfly4(fout, sg),
                3 => kf_bfly3(fout, sg),
                5 => kf_bfly5(fout, sg),
                _ => {}
            }
        }
    }

    /// clt_mdct_backward: `input` read at in_off with `stride`; writes out[out_off .. out_off + N/2 + overlap/2]
    /// (TDAC with the samples already in out[out_off .. out_off+overlap/2]). `scratch` ≥ 480 entries.
    pub fn backward(&self, input: &[f32], in_off: usize, stride: usize, out: &mut [f32], out_off: usize, window: &[f32],
                    overlap: usize, shift: usize, scratch: &mut [Cpx]) {
        let n = MDCT_N >> shift;
        let trig = &self.trig[self.trig_off[shift]..self.trig_off[shift] + (n >> 1)];
        let n2 = n >> 1;
        let n4 = n >> 2;
        let st = &self.ffts[shift];
        debug_assert_eq!(st.nfft, n4);
        let buf = &mut scratch[..n4];
        // Pre-rotate (stored in bit-reversed order)
        for i in 0..n4 {
            let rev = st.bitrev[i] as usize;
            let x1 = input[in_off + 2 * stride * i];
            let x2 = input[in_off + stride * (n2 - 1 - 2 * i)];
            let yr = x2 * trig[i] + x1 * trig[n4 + i];
            let yi = x1 * trig[i] - x2 * trig[n4 + i];
            buf[rev] = Cpx { r: yi, i: yr };
        }
        self.fft_impl(st, buf);
        // Post-rotate and de-shuffle
        let o = out_off + (overlap >> 1);
        for i in 0..(n4 + 1) >> 1 {
            let a = buf[i];
            let mut re = a.i;
            let mut im = a.r;
            let mut t0 = trig[i];
            let mut t1 = trig[n4 + i];
            let mut yr = re * t0 + im * t1;
            let mut yi = re * t1 - im * t0;
            let b = buf[n4 - 1 - i];
            re = b.i;
            im = b.r;
            out[o + 2 * i] = yr;
            out[o + n2 - 1 - 2 * i] = yi;
            t0 = trig[n4 - i - 1];
            t1 = trig[n2 - i - 1];
            yr = re * t0 + im * t1;
            yi = re * t1 - im * t0;
            out[o + n2 - 2 - 2 * i] = yr;
            out[o + 2 * i + 1] = yi;
        }
        // Mirror on both sides for TDAC
        for i in 0..overlap / 2 {
            let x1 = out[out_off + overlap - 1 - i];
            let x2 = out[out_off + i];
            let wp1 = window[i];
            let wp2 = window[overlap - 1 - i];
            out[out_off + i] = wp2 * x2 - wp1 * x1;
            out[out_off + overlap - 1 - i] = wp1 * x2 + wp2 * x1;
        }
    }
}

fn kf_bfly2(fout: &mut [Cpx], n: usize) {
    let tw = 0.7071067812f32;
    for blk in fout[..8 * n].chunks_exact_mut(8) {
        let (a, b) = blk.split_at_mut(4);
        let t = b[0];
        b[0] = csub(a[0], t);
        a[0] = cadd(a[0], t);
        let t = Cpx { r: (b[1].r + b[1].i) * tw, i: (b[1].i - b[1].r) * tw };
        b[1] = csub(a[1], t);
        a[1] = cadd(a[1], t);
        let t = Cpx { r: b[2].i, i: -b[2].r };
        b[2] = csub(a[2], t);
        a[2] = cadd(a[2], t);
        let t = Cpx { r: (b[3].i - b[3].r) * tw, i: -(b[3].i + b[3].r) * tw };
        b[3] = csub(a[3], t);
        a[3] = cadd(a[3], t);
    }
}

fn kf_bfly4(fout: &mut [Cpx], sg: &Stage) {
    let (m, n, mm) = (sg.m, sg.n, sg.mm);
    if m == 1 {
        for f in fout[..4 * n].chunks_exact_mut(4) {
            let (f0, f1, f2, f3) = (f[0], f[1], f[2], f[3]);
            let scratch0 = csub(f0, f2);
            let f0 = cadd(f0, f2);
            let mut scratch1 = cadd(f1, f3);
            f[2] = csub(f0, scratch1);
            f[0] = cadd(f0, scratch1);
            scratch1 = csub(f1, f3);
            f[1] = Cpx { r: scratch0.r + scratch1.i, i: scratch0.i - scratch1.r };
            f[3] = Cpx { r: scratch0.r - scratch1.i, i: scratch0.i + scratch1.r };
        }
    } else {
        for i in 0..n {
            let blk = &mut fout[i * mm..i * mm + 4 * m];
            let (a, r) = blk.split_at_mut(m);
            let (b, r) = r.split_at_mut(m);
            let (c, d) = r.split_at_mut(m);
            for ((((a, b), c), d), t) in a.iter_mut().zip(b.iter_mut()).zip(c.iter_mut()).zip(d.iter_mut()).zip(sg.tw.iter()) {
                let s0 = cmul(*b, t[0]);
                let s1 = cmul(*c, t[1]);
                let s2 = cmul(*d, t[2]);
                let s5 = csub(*a, s1);
                let f0 = cadd(*a, s1);
                let s3 = cadd(s0, s2);
                let s4 = csub(s0, s2);
                *c = csub(f0, s3);
                *a = cadd(f0, s3);
                *b = Cpx { r: s5.r + s4.i, i: s5.i - s4.r };
                *d = Cpx { r: s5.r - s4.i, i: s5.i + s4.r };
            }
        }
    }
}

fn kf_bfly3(fout: &mut [Cpx], sg: &Stage) {
    let (m, n, mm) = (sg.m, sg.n, sg.mm);
    let epi3 = sg.ya;
    for i in 0..n {
        let blk = &mut fout[i * mm..i * mm + 3 * m];
        let (a, r) = blk.split_at_mut(m);
        let (b, c) = r.split_at_mut(m);
        for (((a, b), c), t) in a.iter_mut().zip(b.iter_mut()).zip(c.iter_mut()).zip(sg.tw.iter()) {
            let s1 = cmul(*b, t[0]);
            let s2 = cmul(*c, t[1]);
            let s3 = cadd(s1, s2);
            let mut s0 = csub(s1, s2);
            let f0 = *a;
            let mut fm = Cpx { r: f0.r - s3.r * 0.5, i: f0.i - s3.i * 0.5 };
            s0 = Cpx { r: s0.r * epi3.i, i: s0.i * epi3.i };
            *a = cadd(f0, s3);
            *c = Cpx { r: fm.r + s0.i, i: fm.i - s0.r };
            fm = Cpx { r: fm.r - s0.i, i: fm.i + s0.r };
            *b = fm;
        }
    }
}

fn kf_bfly5(fout: &mut [Cpx], sg: &Stage) {
    let (m, n, mm) = (sg.m, sg.n, sg.mm);
    let ya = sg.ya;
    let yb = sg.yb;
    for i in 0..n {
        let blk = &mut fout[i * mm..i * mm + 5 * m];
        let (f0, r) = blk.split_at_mut(m);
        let (f1, r) = r.split_at_mut(m);
        let (f2, r) = r.split_at_mut(m);
        let (f3, f4) = r.split_at_mut(m);
        for (((((p0, p1), p2), p3), p4), t) in
            f0.iter_mut().zip(f1.iter_mut()).zip(f2.iter_mut()).zip(f3.iter_mut()).zip(f4.iter_mut()).zip(sg.tw.iter())
        {
            let s0 = *p0;
            let s1 = cmul(*p1, t[0]);
            let s2 = cmul(*p2, t[1]);
            let s3 = cmul(*p3, t[2]);
            let s4 = cmul(*p4, t[3]);
            let s7 = cadd(s1, s4);
            let s10 = csub(s1, s4);
            let s8 = cadd(s2, s3);
            let s9 = csub(s2, s3);
            *p0 = Cpx { r: s0.r + (s7.r + s8.r), i: s0.i + (s7.i + s8.i) };
            let s5 = Cpx { r: s0.r + (s7.r * ya.r + s8.r * yb.r), i: s0.i + (s7.i * ya.r + s8.i * yb.r) };
            let s6 = Cpx { r: s10.i * ya.i + s9.i * yb.i, i: -(s10.r * ya.i + s9.r * yb.i) };
            *p1 = csub(s5, s6);
            *p4 = cadd(s5, s6);
            let s11 = Cpx { r: s0.r + (s7.r * yb.r + s8.r * ya.r), i: s0.i + (s7.i * yb.r + s8.i * ya.r) };
            let s12 = Cpx { r: s9.i * ya.i - s10.i * yb.i, i: s10.r * yb.i - s9.r * ya.i };
            *p2 = cadd(s11, s12);
            *p3 = csub(s11, s12);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn factors_match_static_modes() {
        let mut f = [0usize; 16];
        kf_factor(480, &mut f);
        assert_eq!(&f[..10], &[5, 96, 3, 32, 4, 8, 2, 4, 4, 1]);
        let mut f = [0usize; 16];
        kf_factor(60, &mut f);
        assert_eq!(&f[..6], &[5, 12, 3, 4, 4, 1]);
    }
    #[test]
    fn fft_matches_dft() {
        let md = Mdct::new();
        for shift in 0..4 {
            let st = &md.ffts[shift];
            let n = st.nfft;
            let x: Vec<Cpx> = (0..n).map(|k| Cpx { r: ((k * 7 % 13) as f32 - 6.0) / 7.0, i: ((k * 5 % 11) as f32 - 5.0) / 9.0 }).collect();
            let mut buf = vec![Cpx::default(); n];
            for k in 0..n { buf[st.bitrev[k] as usize] = x[k]; }
            md.fft_impl(st, &mut buf);
            for k in 0..n {
                let (mut sr, mut si) = (0f64, 0f64);
                for j in 0..n {
                    let ph = -2.0 * std::f64::consts::PI * (j * k) as f64 / n as f64;
                    sr += x[j].r as f64 * ph.cos() - x[j].i as f64 * ph.sin();
                    si += x[j].r as f64 * ph.sin() + x[j].i as f64 * ph.cos();
                }
                assert!((sr - buf[k].r as f64).abs() < 1e-3 && (si - buf[k].i as f64).abs() < 1e-3, "n={} k={}", n, k);
            }
        }
    }
}
