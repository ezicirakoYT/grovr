//! Parametric Stereo (ISO 14496-3 8.6.4, HE-AAC v2): the PS extension inside SBR data, and the stereo
//! reconstruction in the QMF domain — hybrid analysis of the low bands, the all-pass decorrelator with transient
//! attenuation, the IID / ICC (and IPD / OPD) mixing interpolated across envelopes, and hybrid synthesis.
use super::bits::{Bits, Vlc};
use super::tables as t;
use std::f64::consts::{FRAC_1_SQRT_2, PI, SQRT_2};
use std::sync::OnceLock;

const MAX_ENV: usize = 5;
const NR: usize = 34;
const QMF_SLOTS: i32 = 32;

fn vlcs() -> &'static [Vlc; 10] {
    static V: OnceLock<[Vlc; 10]> = OnceLock::new();
    V.get_or_init(|| {
        let mut at = 0;
        std::array::from_fn(|i| {
            let n = t::PS_HUFF_SIZES[i] as usize;
            let off = t::PS_HUFF_OFFSETS[i] as i32;
            let pairs: Vec<(i32, u8)> = (at..at + n).map(|j| (t::PS_HUFF[2 * j] as i32 + off, t::PS_HUFF[2 * j + 1])).collect();
            at += n;
            Vlc::from_lengths(&pairs, if i <= 5 { 9 } else { 5 })
        })
    })
}
const IID_DF1: usize = 0;
const IID_DT1: usize = 1;
const IID_DF0: usize = 2;
const IID_DT0: usize = 3;
const ICC_DF: usize = 4;
const ICC_DT: usize = 5;
const IPD_DF: usize = 6;
const IPD_DT: usize = 7;
const OPD_DF: usize = 8;
const OPD_DT: usize = 9;

struct Tabs {
    pd_re: [f32; 512],
    pd_im: [f32; 512],
    ha: [[[f32; 4]; 8]; 46],
    hb: [[[f32; 4]; 8]; 46],
    f20_0_8: [[[f32; 2]; 8]; 8],
    f34_0_12: [[[f32; 2]; 8]; 12],
    f34_1_8: [[[f32; 2]; 8]; 8],
    f34_2_4: [[[f32; 2]; 8]; 4],
    q_fract: [[[[f32; 2]; 3]; 50]; 2],
    phi_fract: [[[f32; 2]; 50]; 2],
}

fn proto(filter: &mut [[[f32; 2]; 8]], proto: &[f32; 7], bands: usize) {
    for q in 0..bands {
        for n in 0..7 {
            let theta = 2.0 * PI * (q as f64 + 0.5) * (n as f64 - 6.0) / bands as f64;
            filter[q][n] = [(proto[n] as f64 * theta.cos()) as f32, (proto[n] as f64 * -theta.sin()) as f32];
        }
    }
}

fn tabs() -> &'static Tabs {
    static T: OnceLock<Box<Tabs>> = OnceLock::new();
    T.get_or_init(|| {
        let mut tb = Box::new(Tabs {
            pd_re: [0.0; 512], pd_im: [0.0; 512], ha: [[[0.0; 4]; 8]; 46], hb: [[[0.0; 4]; 8]; 46],
            f20_0_8: [[[0.0; 2]; 8]; 8], f34_0_12: [[[0.0; 2]; 8]; 12], f34_1_8: [[[0.0; 2]; 8]; 8], f34_2_4: [[[0.0; 2]; 8]; 4],
            q_fract: [[[[0.0; 2]; 3]; 50]; 2], phi_fract: [[[0.0; 2]; 50]; 2],
        });
        let s2 = FRAC_1_SQRT_2 as f32;
        let ipd_sin: [f32; 8] = [0.0, s2, 1.0, s2, 0.0, -s2, -1.0, -s2];
        let ipd_cos: [f32; 8] = [1.0, s2, 0.0, -s2, -1.0, -s2, 0.0, s2];
        for p0 in 0..8 {
            for p1 in 0..8 {
                for p2 in 0..8 {
                    let re: f32 = 0.25 * ipd_cos[p0] + 0.5 * ipd_cos[p1] + ipd_cos[p2];
                    let im: f32 = 0.25 * ipd_sin[p0] + 0.5 * ipd_sin[p1] + ipd_sin[p2];
                    let mag = (1.0 / (im as f64).hypot(re as f64)) as f32;
                    tb.pd_re[p0 * 64 + p1 * 8 + p2] = re * mag;
                    tb.pd_im[p0 * 64 + p1 * 8 + p2] = im * mag;
                }
            }
        }
        const IID_DEQ: [f32; 46] = [
            0.05623413251903, 0.12589254117942, 0.19952623149689, 0.31622776601684, 0.44668359215096, 0.63095734448019, 0.79432823472428, 1.0,
            1.25892541179417, 1.58489319246111, 2.23872113856834, 3.16227766016838, 5.01187233627272, 7.94328234724282, 17.7827941003892,
            0.00316227766017, 0.00562341325190, 0.01, 0.01778279410039, 0.03162277660168, 0.05623413251903, 0.07943282347243, 0.11220184543020,
            0.15848931924611, 0.22387211385683, 0.31622776601684, 0.39810717055350, 0.50118723362727, 0.63095734448019, 0.79432823472428, 1.0,
            1.25892541179417, 1.58489319246111, 1.99526231496888, 2.51188643150958, 3.16227766016838, 4.46683592150963, 6.30957344480193,
            8.91250938133745, 12.5892541179417, 17.7827941003892, 31.6227766016838, 56.2341325190349, 100.0, 177.827941003892, 316.227766016837,
        ];
        const ICC_INVQ: [f32; 8] = [1.0, 0.937, 0.84118, 0.60092, 0.36764, 0.0, -0.589, -1.0];
        let acos_icc: [f32; 8] = [0.0, 0.35685527, 0.57133466, 0.92614472, 1.1943263, (PI / 2.0) as f32, 2.2006171, PI as f32];
        for iid in 0..46 {
            let c = IID_DEQ[iid];
            let c1 = SQRT_2 as f32 / (1.0f32 + c * c).sqrt();
            let c2 = c * c1;
            for icc in 0..8 {
                let alpha = 0.5f32 * acos_icc[icc];
                let beta = alpha * (c1 - c2) * FRAC_1_SQRT_2 as f32;
                tb.ha[iid][icc] = [c2 * (beta + alpha).cos(), c1 * (beta - alpha).cos(), c2 * (beta + alpha).sin(), c1 * (beta - alpha).sin()];
                let rho = ICC_INVQ[icc].max(0.05);
                let mut alpha = 0.5f32 * (2.0f32 * c * rho).atan2(c * c - 1.0);
                let mu = c + 1.0 / c;
                let mu = (1.0 + (4.0 * rho * rho - 4.0) / (mu * mu)).sqrt();
                let gamma = ((1.0 - mu) / (1.0 + mu)).sqrt().atan();
                if alpha < 0.0 { alpha = (alpha as f64 + PI / 2.0) as f32; }
                let (ac, as_, gc, gs) = (alpha.cos(), alpha.sin(), gamma.cos(), gamma.sin());
                tb.hb[iid][icc] = [(SQRT_2 * ac as f64 * gc as f64) as f32, (SQRT_2 * as_ as f64 * gc as f64) as f32, (-SQRT_2 * as_ as f64 * gs as f64) as f32, (SQRT_2 * ac as f64 * gs as f64) as f32];
            }
        }
        const F_CENTER_20: [i8; 10] = [-3, -1, 1, 3, 5, 7, 10, 14, 18, 22];
        const F_CENTER_34: [i8; 32] = [2, 6, 10, 14, 18, 22, 26, 30, 34, -10, -6, -2, 51, 57, 15, 21, 27, 33, 39, 45, 54, 66, 78, 42, 102, 66, 78, 90, 102, 114, 126, 90];
        let links: [f32; 3] = [0.43, 0.75, 0.347];
        let gain_d: f32 = 0.39;
        for k in 0..30 {
            let fc = if k < 10 { F_CENTER_20[k] as f64 * 0.125 } else { k as f64 - 6.5 };
            for m in 0..3 { let th = -PI * links[m] as f64 * fc; tb.q_fract[0][k][m] = [th.cos() as f32, th.sin() as f32]; }
            let th = -PI * gain_d as f64 * fc;
            tb.phi_fract[0][k] = [th.cos() as f32, th.sin() as f32];
        }
        for k in 0..50 {
            let fc = if k < 32 { F_CENTER_34[k] as f64 / 24.0 } else { k as f64 - 26.5 };
            for m in 0..3 { let th = -PI * links[m] as f64 * fc; tb.q_fract[1][k][m] = [th.cos() as f32, th.sin() as f32]; }
            let th = -PI * gain_d as f64 * fc;
            tb.phi_fract[1][k] = [th.cos() as f32, th.sin() as f32];
        }
        const G0_Q8: [f32; 7] = [0.00746082949812, 0.02270420949825, 0.04546865930473, 0.07266113929591, 0.09885108575264, 0.11793710567217, 0.125];
        const G0_Q12: [f32; 7] = [0.04081179924692, 0.03812810994926, 0.05144908135699, 0.06399831151592, 0.07428313801106, 0.08100347892914, 0.08333333333333];
        const G1_Q8: [f32; 7] = [0.01565675600122, 0.03752716391991, 0.05417891378782, 0.08417044116767, 0.10307344158036, 0.12222452249753, 0.125];
        const G2_Q4: [f32; 7] = [-0.05908211155639, -0.04871498374946, 0.0, 0.07778723915851, 0.16486303567403, 0.23279856662996, 0.25];
        proto(&mut tb.f20_0_8, &G0_Q8, 8);
        proto(&mut tb.f34_0_12, &G0_Q12, 12);
        proto(&mut tb.f34_1_8, &G1_Q8, 8);
        proto(&mut tb.f34_2_4, &G2_Q4, 4);
        tb
    })
}

const NR_PAR_BANDS: [usize; 2] = [20, 34];
const NR_IPDOPD_BANDS: [usize; 2] = [11, 17];
const NR_BANDS: [usize; 2] = [71, 91];
const DECAY_CUTOFF: [i32; 2] = [10, 32];
const NR_ALLPASS_BANDS: [usize; 2] = [30, 50];
const SHORT_DELAY_BAND: [usize; 2] = [42, 62];
const MAX_DELAY: usize = 14;
const MAX_AP_DELAY: usize = 5;

type Cplx = [f32; 2];

pub struct Ps {
    pub start: bool,
    /// PS headers read so far
    pub headers: u32,
    enable_iid: bool,
    iid_quant: usize,
    nr_iid_par: usize,
    nr_ipdopd_par: usize,
    enable_icc: bool,
    icc_mode: u32,
    nr_icc_par: usize,
    enable_ext: bool,
    frame_class: u32,
    num_env_old: usize,
    num_env: usize,
    enable_ipdopd: bool,
    border_position: [i32; MAX_ENV + 1],
    iid_par: [[i8; NR]; MAX_ENV],
    icc_par: [[i8; NR]; MAX_ENV],
    ipd_par: [[i8; NR]; MAX_ENV],
    opd_par: [[i8; NR]; MAX_ENV],
    is34bands: bool,
    is34bands_old: bool,
    in_buf: Box<[[Cplx; 44]; 5]>,
    delay: Box<[[Cplx; 32 + MAX_DELAY]; 91]>,
    ap_delay: Box<[[[Cplx; 32 + MAX_AP_DELAY]; 3]; 50]>,
    peak_decay_nrg: [f32; 34],
    power_smooth: [f32; 34],
    peak_decay_diff_smooth: [f32; 34],
    h11: [[[f32; NR]; MAX_ENV + 1]; 2],
    h12: [[[f32; NR]; MAX_ENV + 1]; 2],
    h21: [[[f32; NR]; MAX_ENV + 1]; 2],
    h22: [[[f32; NR]; MAX_ENV + 1]; 2],
    lbuf: Box<[[Cplx; 32]; 91]>,
    rbuf: Box<[[Cplx; 32]; 91]>,
    opd_hist: [i8; NR],
    ipd_hist: [i8; NR],
}

impl Ps {
    pub fn new() -> Ps {
        Ps {
            start: false, headers: 0, enable_iid: false, iid_quant: 0, nr_iid_par: 0, nr_ipdopd_par: 0, enable_icc: false, icc_mode: 0, nr_icc_par: 0,
            enable_ext: false, frame_class: 0, num_env_old: 0, num_env: 0, enable_ipdopd: false, border_position: [0; MAX_ENV + 1],
            iid_par: [[0; NR]; MAX_ENV], icc_par: [[0; NR]; MAX_ENV], ipd_par: [[0; NR]; MAX_ENV], opd_par: [[0; NR]; MAX_ENV],
            is34bands: false, is34bands_old: false, in_buf: Box::new([[[0.0; 2]; 44]; 5]), delay: Box::new([[[0.0; 2]; 46]; 91]),
            ap_delay: Box::new([[[[0.0; 2]; 37]; 3]; 50]), peak_decay_nrg: [0.0; 34], power_smooth: [0.0; 34], peak_decay_diff_smooth: [0.0; 34],
            h11: [[[0.0; NR]; MAX_ENV + 1]; 2], h12: [[[0.0; NR]; MAX_ENV + 1]; 2], h21: [[[0.0; NR]; MAX_ENV + 1]; 2], h22: [[[0.0; NR]; MAX_ENV + 1]; 2],
            lbuf: Box::new([[[0.0; 2]; 32]; 91]), rbuf: Box::new([[[0.0; 2]; 32]; 91]), opd_hist: [0; NR], ipd_hist: [0; NR],
        }
    }

    /// `kind`: 0 iid, 1 icc, 2 ipd/opd (with `opd` choosing the array). Returns false on a bad value.
    fn read_par(&mut self, b: &mut Bits, kind: u8, opd: bool, table: usize, e: usize, dt: bool) -> bool {
        let v = &vlcs()[table];
        let num = match kind { 0 => self.nr_iid_par, 1 => self.nr_icc_par, _ => self.nr_ipdopd_par };
        let iid_quant = self.iid_quant as i32;
        let par = match kind { 0 => &mut self.iid_par, 1 => &mut self.icc_par, _ => if opd { &mut self.opd_par } else { &mut self.ipd_par } };
        let bad = |val: i32| match kind { 0 => val.abs() > 7 + 8 * iid_quant, 1 => !(0..=7).contains(&val), _ => false };
        if dt {
            let e_prev = if e > 0 { e as i32 - 1 } else { self.num_env_old as i32 - 1 }.max(0) as usize;
            for b_ in 0..num {
                let Some(d) = v.read(b) else { return false };
                let mut val = par[e_prev][b_] as i32 + d;
                if kind == 2 { val &= 7; }
                par[e][b_] = val as i8;
                if bad(val) { return false; }
            }
        } else {
            let mut val = 0i32;
            for b_ in 0..num {
                let Some(d) = v.read(b) else { return false };
                val += d;
                if kind == 2 { val &= 7; }
                par[e][b_] = val as i8;
                if bad(val) { return false; }
            }
        }
        true
    }

    fn fail(&mut self, b: &mut Bits, start: usize, bits_left: usize) -> usize {
        self.start = false;
        b.seek(start + bits_left);
        self.iid_par = [[0; NR]; MAX_ENV];
        self.icc_par = [[0; NR]; MAX_ENV];
        self.ipd_par = [[0; NR]; MAX_ENV];
        self.opd_par = [[0; NR]; MAX_ENV];
        bits_left
    }

    /// The PS data of an SBR extension (`bits_left` bits at most); returns the bits it used.
    pub fn read(&mut self, b: &mut Bits, bits_left: usize) -> usize {
        const NUM_ENV_TAB: [[usize; 4]; 2] = [[0, 1, 2, 4], [1, 2, 3, 4]];
        const NR_IIDICC: [usize; 6] = [10, 20, 34, 10, 20, 34];
        const NR_IIDOPD: [usize; 6] = [5, 11, 17, 5, 11, 17];
        let start = b.pos();
        let header = b.bit();
        if header {
            self.headers += 1;
            self.enable_iid = b.bit();
            if self.enable_iid {
                let mode = b.get(3) as usize;
                if mode > 5 { return self.fail(b, start, bits_left); }
                self.nr_iid_par = NR_IIDICC[mode];
                self.iid_quant = (mode > 2) as usize;
                self.nr_ipdopd_par = NR_IIDOPD[mode];
            }
            self.enable_icc = b.bit();
            if self.enable_icc {
                self.icc_mode = b.get(3);
                if self.icc_mode > 5 { return self.fail(b, start, bits_left); }
                self.nr_icc_par = NR_IIDICC[self.icc_mode as usize];
            }
            self.enable_ext = b.bit();
        }
        self.frame_class = b.get(1);
        self.num_env_old = self.num_env;
        self.num_env = NUM_ENV_TAB[self.frame_class as usize][b.get(2) as usize];
        self.border_position[0] = -1;
        if self.frame_class != 0 {
            for e in 1..=self.num_env {
                self.border_position[e] = b.get(5) as i32;
                if self.border_position[e] < self.border_position[e - 1] { return self.fail(b, start, bits_left); }
            }
        } else {
            let log2 = [0, 0, 1, 2, 2][self.num_env];
            for e in 1..=self.num_env { self.border_position[e] = ((e as i32 * QMF_SLOTS) >> log2) - 1; }
        }
        if self.enable_iid {
            for e in 0..self.num_env {
                let dt = b.bit();
                let table = [IID_DF0, IID_DF1, IID_DT0, IID_DT1][2 * dt as usize + self.iid_quant];
                if !self.read_par(b, 0, false, table, e, dt) { return self.fail(b, start, bits_left); }
            }
        } else {
            self.iid_par = [[0; NR]; MAX_ENV];
        }
        if self.enable_icc {
            for e in 0..self.num_env {
                let dt = b.bit();
                if !self.read_par(b, 1, false, if dt { ICC_DT } else { ICC_DF }, e, dt) { return self.fail(b, start, bits_left); }
            }
        } else {
            self.icc_par = [[0; NR]; MAX_ENV];
        }
        if self.enable_ext {
            let mut cnt = b.get(4) as i64;
            if cnt == 15 { cnt += b.get(8) as i64; }
            cnt *= 8;
            while cnt > 7 {
                let id = b.get(2);
                let at = b.pos();
                if id == 0 {
                    self.enable_ipdopd = b.bit();
                    if self.enable_ipdopd {
                        for e in 0..self.num_env {
                            let dt = b.bit();
                            self.read_par(b, 2, false, if dt { IPD_DT } else { IPD_DF }, e, dt);
                            let dt = b.bit();
                            self.read_par(b, 2, true, if dt { OPD_DT } else { OPD_DF }, e, dt);
                        }
                    }
                    b.skip(1);
                }
                cnt -= 2 + (b.pos() - at) as i64;
            }
            if cnt < 0 { return self.fail(b, start, bits_left); }
            b.skip(cnt as usize);
        }
        // a last envelope that doesn't reach the frame end gets a copy of the one before
        if self.num_env == 0 || self.border_position[self.num_env] < QMF_SLOTS - 1 {
            let source = if self.num_env > 0 { self.num_env as i32 - 1 } else { self.num_env_old as i32 - 1 };
            let ne = self.num_env;
            if source >= 0 && source as usize != ne {
                let s = source as usize;
                if self.enable_iid { self.iid_par[ne] = self.iid_par[s]; }
                if self.enable_icc { self.icc_par[ne] = self.icc_par[s]; }
                if self.enable_ipdopd { self.ipd_par[ne] = self.ipd_par[s]; self.opd_par[ne] = self.opd_par[s]; }
            }
            if self.enable_iid && self.iid_par[ne][..self.nr_iid_par].iter().any(|&v| (v as i32).abs() > 7 + 8 * self.iid_quant as i32) { return self.fail(b, start, bits_left); }
            if self.enable_icc && self.icc_par[ne][..self.nr_iid_par.min(NR)].iter().any(|&v| !(0..=7).contains(&v)) { return self.fail(b, start, bits_left); }
            self.num_env += 1;
            self.border_position[self.num_env] = QMF_SLOTS - 1;
        }
        self.is34bands_old = self.is34bands;
        if self.enable_iid || self.enable_icc {
            self.is34bands = (self.enable_iid && self.nr_iid_par == 34) || (self.enable_icc && self.nr_icc_par == 34);
        }
        if !self.enable_ipdopd {
            self.ipd_par = [[0; NR]; MAX_ENV];
            self.opd_par = [[0; NR]; MAX_ENV];
        }
        if header { self.start = true; }
        let used = b.pos() - start;
        if used <= bits_left { return used; }
        self.fail(b, start, bits_left)
    }

    fn hybrid_analysis(&mut self, l: &[[[f32; 64]; 38]; 2], is34: bool) {
        let tb = tabs();
        for i in 0..5 { for j in 0..38 { self.in_buf[i][j + 6] = [l[0][j][i], l[1][j][i]]; } }
        let out = &mut self.lbuf;
        let ana = |out: &mut [[Cplx; 32]], base: usize, inp: &[Cplx], filter: &[[[f32; 2]; 8]], n: usize, i: usize| {
            let mut inre0 = [0f32; 6];
            let mut inre1 = [0f32; 6];
            let mut inim0 = [0f32; 6];
            let mut inim1 = [0f32; 6];
            for j in 0..6 {
                inre0[j] = inp[j][0] + inp[12 - j][0];
                inre1[j] = inp[j][1] - inp[12 - j][1];
                inim0[j] = inp[j][1] + inp[12 - j][1];
                inim1[j] = inp[j][0] - inp[12 - j][0];
            }
            for q in 0..n {
                let mut sr = filter[q][6][0] * inp[6][0];
                let mut si = filter[q][6][0] * inp[6][1];
                for j in 0..6 {
                    sr += filter[q][j][0] * inre0[j] - filter[q][j][1] * inre1[j];
                    si += filter[q][j][0] * inim0[j] + filter[q][j][1] * inim1[j];
                }
                out[base + q][i] = [sr, si];
            }
        };
        if is34 {
            for i in 0..32 {
                ana(&mut out[..], 0, &self.in_buf[0][i..i + 13], &tb.f34_0_12, 12, i);
                ana(&mut out[..], 12, &self.in_buf[1][i..i + 13], &tb.f34_1_8, 8, i);
                ana(&mut out[..], 20, &self.in_buf[2][i..i + 13], &tb.f34_2_4, 4, i);
                ana(&mut out[..], 24, &self.in_buf[3][i..i + 13], &tb.f34_2_4, 4, i);
                ana(&mut out[..], 28, &self.in_buf[4][i..i + 13], &tb.f34_2_4, 4, i);
            }
            for i in 5..64 { for j in 0..32 { out[27 + i][j] = [l[0][j][i], l[1][j][i]]; } }
        } else {
            let mut temp = [[[0f32; 2]; 32]; 8];
            for i in 0..32 {
                ana(&mut temp[..], 0, &self.in_buf[0][i..i + 13], &tb.f20_0_8, 8, i);
                out[0][i] = temp[6][i];
                out[1][i] = temp[7][i];
                out[2][i] = temp[0][i];
                out[3][i] = temp[1][i];
                out[4][i] = [temp[2][i][0] + temp[5][i][0], temp[2][i][1] + temp[5][i][1]];
                out[5][i] = [temp[3][i][0] + temp[4][i][0], temp[3][i][1] + temp[4][i][1]];
            }
            const G1_Q2: [f32; 7] = [0.0, 0.01899487526049, 0.0, -0.07293139167538, 0.0, 0.30596630545168, 0.5];
            for (src, base, reverse) in [(1usize, 6usize, true), (2, 8, false)] {
                for i in 0..32 {
                    let inp = &self.in_buf[src][i..i + 13];
                    let re_in = G1_Q2[6] * inp[6][0];
                    let im_in = G1_Q2[6] * inp[6][1];
                    let (mut re_op, mut im_op) = (0f32, 0f32);
                    let mut j = 0;
                    while j < 6 {
                        re_op += G1_Q2[j + 1] * (inp[j + 1][0] + inp[12 - j - 1][0]);
                        im_op += G1_Q2[j + 1] * (inp[j + 1][1] + inp[12 - j - 1][1]);
                        j += 2;
                    }
                    let (a, bb) = if reverse { (base + 1, base) } else { (base, base + 1) };
                    out[a][i] = [re_in + re_op, im_in + im_op];
                    out[bb][i] = [re_in - re_op, im_in - im_op];
                }
            }
            for i in 3..64 { for j in 0..32 { out[7 + i][j] = [l[0][j][i], l[1][j][i]]; } }
        }
        for i in 0..5 { let tmp: [Cplx; 6] = self.in_buf[i][32..38].try_into().unwrap(); self.in_buf[i][..6].copy_from_slice(&tmp); }
    }

    fn decorrelation(&mut self, is34: bool) {
        let tb = tabs();
        let k_to_i: &[u8] = if is34 { &t::K_TO_I_34 } else { &t::K_TO_I_20 };
        let i34 = is34 as usize;
        let mut power = [[0f32; 32]; 34];
        let mut transient = [[0f32; 32]; 34];
        if is34 != self.is34bands_old {
            self.peak_decay_nrg = [0.0; 34];
            self.power_smooth = [0.0; 34];
            self.peak_decay_diff_smooth = [0.0; 34];
            for d in self.delay.iter_mut() { *d = [[0.0; 2]; 46]; }
            for d in self.ap_delay.iter_mut() { *d = [[[0.0; 2]; 37]; 3]; }
        }
        let s = &self.lbuf;
        for k in 0..NR_BANDS[i34] {
            let i = k_to_i[k] as usize;
            for n in 0..32 { power[i][n] += s[k][n][0] * s[k][n][0] + s[k][n][1] * s[k][n][1]; }
        }
        const PEAK_DECAY: f32 = 0.76592833836465;
        for i in 0..NR_PAR_BANDS[i34] {
            for n in 0..32 {
                let decayed = PEAK_DECAY * self.peak_decay_nrg[i];
                self.peak_decay_nrg[i] = decayed.max(power[i][n]);
                self.power_smooth[i] += 0.25 * (power[i][n] - self.power_smooth[i]);
                self.peak_decay_diff_smooth[i] += 0.25 * (self.peak_decay_nrg[i] - power[i][n] - self.peak_decay_diff_smooth[i]);
                let denom = 1.5 * self.peak_decay_diff_smooth[i];
                transient[i][n] = if denom > self.power_smooth[i] { self.power_smooth[i] / denom } else { 1.0 };
            }
        }
        const A: [f32; 3] = [0.65143905753106, 0.56471812200776, 0.48954165955695];
        let out = &mut self.rbuf;
        let mut k = 0;
        while k < NR_ALLPASS_BANDS[i34] {
            let b = k_to_i[k] as usize;
            let g_decay = (1.0f32 - 0.05 * (k as i32 - DECAY_CUTOFF[i34]) as f32).clamp(0.0, 1.0);
            let d = &mut self.delay[k];
            d.copy_within(32..46, 0);
            d[MAX_DELAY..].copy_from_slice(&s[k]);
            let ap = &mut self.ap_delay[k];
            for m in 0..3 { ap[m].copy_within(32..37, 0); }
            let phi = tb.phi_fract[i34][k];
            let qf = &tb.q_fract[i34][k];
            let ag = [A[0] * g_decay, A[1] * g_decay, A[2] * g_decay];
            for n in 0..32 {
                let dl = d[n + MAX_DELAY - 2];
                let mut in_re = dl[0] * phi[0] - dl[1] * phi[1];
                let mut in_im = dl[0] * phi[1] + dl[1] * phi[0];
                for m in 0..3 {
                    let a_re = ag[m] * in_re;
                    let a_im = ag[m] * in_im;
                    let ld = ap[m][n + 2 - m];
                    let (apd_re, apd_im) = (in_re, in_im);
                    in_re = ld[0] * qf[m][0] - ld[1] * qf[m][1];
                    in_re -= a_re;
                    in_im = ld[0] * qf[m][1] + ld[1] * qf[m][0];
                    in_im -= a_im;
                    ap[m][n + 5] = [apd_re + ag[m] * in_re, apd_im + ag[m] * in_im];
                }
                out[k][n] = [transient[b][n] * in_re, transient[b][n] * in_im];
            }
            k += 1;
        }
        while k < NR_BANDS[i34] {
            let i = k_to_i[k] as usize;
            let d = &mut self.delay[k];
            d.copy_within(32..46, 0);
            d[MAX_DELAY..].copy_from_slice(&s[k]);
            let lag = if k < SHORT_DELAY_BAND[i34] { 14 } else { 1 };
            for n in 0..32 {
                let v = d[n + MAX_DELAY - lag];
                out[k][n] = [v[0] * transient[i][n], v[1] * transient[i][n]];
            }
            k += 1;
        }
    }

    fn stereo_processing(&mut self, is34: bool) {
        let tb = tabs();
        let i34 = is34 as usize;
        let k_to_i: &[u8] = if is34 { &t::K_TO_I_34 } else { &t::K_TO_I_20 };
        let lut = if self.icc_mode < 3 { &tb.ha } else { &tb.hb };
        let ne_old = self.num_env_old;
        if ne_old > 0 {
            for h in [&mut self.h11, &mut self.h12, &mut self.h21, &mut self.h22] {
                h[0][0] = h[0][ne_old.min(MAX_ENV)];
                h[1][0] = h[1][ne_old.min(MAX_ENV)];
            }
        }
        let mut iid_m = [[0i8; NR]; MAX_ENV];
        let mut icc_m = [[0i8; NR]; MAX_ENV];
        let mut ipd_m = [[0i8; NR]; MAX_ENV];
        let mut opd_m = [[0i8; NR]; MAX_ENV];
        let ne = self.num_env;
        let remap = |dst: &mut [[i8; NR]; MAX_ENV], src: &[[i8; NR]; MAX_ENV], num: usize, full: bool| {
            for e in 0..ne {
                let (p, m) = (&src[e], &mut dst[e]);
                if is34 {
                    if num == 20 || num == 11 { map_20_to_34(m, p, full); }
                    else if num == 10 || num == 5 { map_10_to_34(m, p, full); }
                    else { *m = *p; }
                } else if num == 34 || num == 17 { map_34_to_20(m, p, full); }
                else if num == 10 || num == 5 { map_10_to_20(m, p, full); }
                else { *m = *p; }
            }
        };
        remap(&mut iid_m, &self.iid_par, self.nr_iid_par, true);
        remap(&mut icc_m, &self.icc_par, self.nr_icc_par, true);
        if self.enable_ipdopd {
            remap(&mut ipd_m, &self.ipd_par, self.nr_ipdopd_par, false);
            remap(&mut opd_m, &self.opd_par, self.nr_ipdopd_par, false);
        }
        if is34 && !self.is34bands_old {
            for h in [&mut self.h11, &mut self.h12, &mut self.h21, &mut self.h22] { val_20_to_34(&mut h[0][0]); val_20_to_34(&mut h[1][0]); }
            self.ipd_hist = [0; NR];
            self.opd_hist = [0; NR];
        } else if !is34 && self.is34bands_old {
            for h in [&mut self.h11, &mut self.h12, &mut self.h21, &mut self.h22] { val_34_to_20(&mut h[0][0]); val_34_to_20(&mut h[1][0]); }
            self.ipd_hist = [0; NR];
            self.opd_hist = [0; NR];
        }
        let iq = 23 * self.iid_quant as i32;
        for e in 0..ne {
            for b in 0..NR_PAR_BANDS[i34] {
                let row = (iid_m[e][b] as i32 + 7 + iq).clamp(0, 45) as usize;
                let h = lut[row][(icc_m[e][b] as usize).min(7)];
                let (mut h11, mut h12, mut h21, mut h22) = (h[0], h[1], h[2], h[3]);
                if self.enable_ipdopd && b < NR_IPDOPD_BANDS[i34] {
                    let opd_idx = (self.opd_hist[b] as usize * 8 + opd_m[e][b] as usize) & 511;
                    let ipd_idx = (self.ipd_hist[b] as usize * 8 + ipd_m[e][b] as usize) & 511;
                    let (opd_re, opd_im) = (tb.pd_re[opd_idx], tb.pd_im[opd_idx]);
                    let (ipd_re, ipd_im) = (tb.pd_re[ipd_idx], tb.pd_im[ipd_idx]);
                    self.opd_hist[b] = (opd_idx & 0x3F) as i8;
                    self.ipd_hist[b] = (ipd_idx & 0x3F) as i8;
                    let ipd_adj_re = opd_re * ipd_re + opd_im * ipd_im;
                    let ipd_adj_im = opd_im * ipd_re - opd_re * ipd_im;
                    let h11i = h11 * opd_im;
                    h11 *= opd_re;
                    let h12i = h12 * ipd_adj_im;
                    h12 *= ipd_adj_re;
                    let h21i = h21 * opd_im;
                    h21 *= opd_re;
                    let h22i = h22 * ipd_adj_im;
                    h22 *= ipd_adj_re;
                    self.h11[1][e + 1][b] = h11i;
                    self.h12[1][e + 1][b] = h12i;
                    self.h21[1][e + 1][b] = h21i;
                    self.h22[1][e + 1][b] = h22i;
                }
                self.h11[0][e + 1][b] = h11;
                self.h12[0][e + 1][b] = h12;
                self.h21[0][e + 1][b] = h21;
                self.h22[0][e + 1][b] = h22;
            }
            let start = self.border_position[e];
            let stop = self.border_position[e + 1];
            let len = stop - start;
            if len <= 0 { continue; }
            let width = 1.0f32 / len as f32;
            for k in 0..NR_BANDS[i34] {
                let b = k_to_i[k] as usize;
                let mut h = [[0f32; 4]; 2];
                h[0] = [self.h11[0][e][b], self.h12[0][e][b], self.h21[0][e][b], self.h22[0][e][b]];
                if self.enable_ipdopd {
                    let neg = (is34 && (9..=13).contains(&k)) || (!is34 && k <= 1);
                    let s = if neg { -1.0 } else { 1.0 };
                    h[1] = [s * self.h11[1][e][b], s * self.h12[1][e][b], s * self.h21[1][e][b], s * self.h22[1][e][b]];
                }
                let mut hs = [[0f32; 4]; 2];
                let next = [[self.h11[0][e + 1][b], self.h12[0][e + 1][b], self.h21[0][e + 1][b], self.h22[0][e + 1][b]],
                            [self.h11[1][e + 1][b], self.h12[1][e + 1][b], self.h21[1][e + 1][b], self.h22[1][e + 1][b]]];
                for j in 0..4 { hs[0][j] = (next[0][j] - h[0][j]) * width; }
                if self.enable_ipdopd { for j in 0..4 { hs[1][j] = (next[1][j] - h[1][j]) * width; } }
                let (l, r) = (&mut self.lbuf[k], &mut self.rbuf[k]);
                let s0 = (start + 1) as usize;
                if !self.enable_ipdopd {
                    let (mut h0, mut h1, mut h2, mut h3) = (h[0][0], h[0][1], h[0][2], h[0][3]);
                    for n in s0..s0 + len as usize {
                        let (lr, li, rr, ri) = (l[n][0], l[n][1], r[n][0], r[n][1]);
                        h0 += hs[0][0];
                        h1 += hs[0][1];
                        h2 += hs[0][2];
                        h3 += hs[0][3];
                        l[n] = [h0 * lr + h2 * rr, h0 * li + h2 * ri];
                        r[n] = [h1 * lr + h3 * rr, h1 * li + h3 * ri];
                    }
                } else {
                    let mut hh = h;
                    for n in s0..s0 + len as usize {
                        let (lr, li, rr, ri) = (l[n][0], l[n][1], r[n][0], r[n][1]);
                        for j in 0..4 { hh[0][j] += hs[0][j]; hh[1][j] += hs[1][j]; }
                        l[n] = [hh[0][0] * lr + hh[0][2] * rr - hh[1][0] * li - hh[1][2] * ri, hh[0][0] * li + hh[0][2] * ri + hh[1][0] * lr + hh[1][2] * rr];
                        r[n] = [hh[0][1] * lr + hh[0][3] * rr - hh[1][1] * li - hh[1][3] * ri, hh[0][1] * li + hh[0][3] * ri + hh[1][1] * lr + hh[1][3] * rr];
                    }
                }
            }
        }
    }

    fn hybrid_synthesis(out: &mut [[[f32; 64]; 38]; 2], inp: &[[Cplx; 32]; 91], is34: bool) {
        for n in 0..32 {
            if is34 {
                for c in 0..2 {
                    let mut v = [0f32; 5];
                    for i in 0..12 { v[0] += inp[i][n][c]; }
                    for i in 0..8 { v[1] += inp[12 + i][n][c]; }
                    for i in 0..4 { v[2] += inp[20 + i][n][c]; v[3] += inp[24 + i][n][c]; v[4] += inp[28 + i][n][c]; }
                    out[c][n][..5].copy_from_slice(&v);
                }
                for i in 5..64 { out[0][n][i] = inp[27 + i][n][0]; out[1][n][i] = inp[27 + i][n][1]; }
            } else {
                for c in 0..2 {
                    out[c][n][0] = inp[0][n][c] + inp[1][n][c] + inp[2][n][c] + inp[3][n][c] + inp[4][n][c] + inp[5][n][c];
                    out[c][n][1] = inp[6][n][c] + inp[7][n][c];
                    out[c][n][2] = inp[8][n][c] + inp[9][n][c];
                }
                for i in 3..64 { out[0][n][i] = inp[7 + i][n][0]; out[1][n][i] = inp[7 + i][n][1]; }
            }
        }
    }

    /// Stereo from the mono QMF signal in `l`: `l` becomes the left channel, `r` the right. `top`: the highest
    /// QMF band in use.
    pub fn apply(&mut self, l: &mut [[[f32; 64]; 38]; 2], r: &mut [[[f32; 64]; 38]; 2], top: usize) {
        let is34 = self.is34bands;
        let i34 = is34 as usize;
        let top = (top + NR_BANDS[i34]).saturating_sub(64).min(NR_BANDS[i34]);
        for d in self.delay[top..NR_BANDS[i34]].iter_mut() { *d = [[0.0; 2]; 46]; }
        if top < NR_ALLPASS_BANDS[i34] { for d in self.ap_delay[top..NR_ALLPASS_BANDS[i34]].iter_mut() { *d = [[[0.0; 2]; 37]; 3]; } }
        self.hybrid_analysis(l, is34);
        self.decorrelation(is34);
        self.stereo_processing(is34);
        Ps::hybrid_synthesis(l, &self.lbuf, is34);
        Ps::hybrid_synthesis(r, &self.rbuf, is34);
    }
}

fn map_10_to_20(m: &mut [i8; NR], p: &[i8; NR], full: bool) {
    let mut b: i32 = if full { 9 } else { m[10] = 0; 4 };
    while b >= 0 { let u = b as usize; m[2 * u + 1] = p[u]; m[2 * u] = p[u]; b -= 1; }
}

fn map_34_to_20(m: &mut [i8; NR], p: &[i8; NR], full: bool) {
    let p = |i: usize| p[i] as i32;
    let mut v = [0i32; 20];
    v[0] = (2 * p(0) + p(1)) / 3;
    v[1] = (p(1) + 2 * p(2)) / 3;
    v[2] = (2 * p(3) + p(4)) / 3;
    v[3] = (p(4) + 2 * p(5)) / 3;
    v[4] = (p(6) + p(7)) / 2;
    v[5] = (p(8) + p(9)) / 2;
    v[6] = p(10);
    v[7] = p(11);
    v[8] = (p(12) + p(13)) / 2;
    v[9] = (p(14) + p(15)) / 2;
    v[10] = p(16);
    let n = if full {
        v[11] = p(17);
        v[12] = p(18);
        v[13] = p(19);
        v[14] = (p(20) + p(21)) / 2;
        v[15] = (p(22) + p(23)) / 2;
        v[16] = (p(24) + p(25)) / 2;
        v[17] = (p(26) + p(27)) / 2;
        v[18] = (p(28) + p(29) + p(30) + p(31)) / 4;
        v[19] = (p(32) + p(33)) / 2;
        20
    } else { 11 };
    for i in 0..n { m[i] = v[i] as i8; }
}

fn map_10_to_34(m: &mut [i8; NR], p: &[i8; NR], full: bool) {
    if full {
        for i in 28..34 { m[i] = p[9]; }
        for i in 24..28 { m[i] = p[8]; }
        for i in 20..24 { m[i] = p[7]; }
        m[19] = p[6]; m[18] = p[6];
        m[17] = p[5]; m[16] = p[5];
    } else {
        m[16] = 0;
    }
    for i in 12..16 { m[i] = p[4]; }
    m[11] = p[3]; m[10] = p[3];
    for i in 6..10 { m[i] = p[2]; }
    m[5] = p[1]; m[4] = p[1]; m[3] = p[1];
    m[2] = p[0]; m[1] = p[0]; m[0] = p[0];
}

fn map_20_to_34(m: &mut [i8; NR], p: &[i8; NR], full: bool) {
    if full {
        m[33] = p[19]; m[32] = p[19];
        m[31] = p[18]; m[30] = p[18]; m[29] = p[18]; m[28] = p[18];
        m[27] = p[17]; m[26] = p[17];
        m[25] = p[16]; m[24] = p[16];
        m[23] = p[15]; m[22] = p[15];
        m[21] = p[14]; m[20] = p[14];
        m[19] = p[13];
        m[18] = p[12];
        m[17] = p[11];
    }
    m[16] = p[10];
    m[15] = p[9]; m[14] = p[9];
    m[13] = p[8]; m[12] = p[8];
    m[11] = p[7];
    m[10] = p[6];
    m[9] = p[5]; m[8] = p[5];
    m[7] = p[4]; m[6] = p[4];
    m[5] = p[3];
    m[4] = ((p[2] as i32 + p[3] as i32) / 2) as i8;
    m[3] = p[2];
    m[2] = p[1];
    m[1] = ((p[0] as i32 + p[1] as i32) / 2) as i8;
    m[0] = p[0];
}

fn val_34_to_20(p: &mut [f32; NR]) {
    p[0] = (2.0 * p[0] + p[1]) * 0.33333333;
    p[1] = (p[1] + 2.0 * p[2]) * 0.33333333;
    p[2] = (2.0 * p[3] + p[4]) * 0.33333333;
    p[3] = (p[4] + 2.0 * p[5]) * 0.33333333;
    p[4] = (p[6] + p[7]) * 0.5;
    p[5] = (p[8] + p[9]) * 0.5;
    p[6] = p[10];
    p[7] = p[11];
    p[8] = (p[12] + p[13]) * 0.5;
    p[9] = (p[14] + p[15]) * 0.5;
    p[10] = p[16];
    p[11] = p[17];
    p[12] = p[18];
    p[13] = p[19];
    p[14] = (p[20] + p[21]) * 0.5;
    p[15] = (p[22] + p[23]) * 0.5;
    p[16] = (p[24] + p[25]) * 0.5;
    p[17] = (p[26] + p[27]) * 0.5;
    p[18] = (p[28] + p[29] + p[30] + p[31]) * 0.25;
    p[19] = (p[32] + p[33]) * 0.5;
}

fn val_20_to_34(p: &mut [f32; NR]) {
    p[33] = p[19]; p[32] = p[19];
    p[31] = p[18]; p[30] = p[18]; p[29] = p[18]; p[28] = p[18];
    p[27] = p[17]; p[26] = p[17];
    p[25] = p[16]; p[24] = p[16];
    p[23] = p[15]; p[22] = p[15];
    p[21] = p[14]; p[20] = p[14];
    p[19] = p[13];
    p[18] = p[12];
    p[17] = p[11];
    p[16] = p[10];
    p[15] = p[9]; p[14] = p[9];
    p[13] = p[8]; p[12] = p[8];
    p[11] = p[7];
    p[10] = p[6];
    p[9] = p[5]; p[8] = p[5];
    p[7] = p[4]; p[6] = p[4];
    p[5] = p[3];
    p[4] = (p[2] + p[3]) * 0.5;
    p[3] = p[2];
    p[2] = p[1];
    p[1] = (p[0] + p[1]) * 0.5;
}
