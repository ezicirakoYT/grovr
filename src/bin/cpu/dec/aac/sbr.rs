//! Spectral Band Replication (ISO 14496-3 4.6.18): the bitstream (header, grid, envelopes, noise floors,
//! sinusoids, the PS extension), the frequency band tables, the 32-band analysis and 64-band synthesis QMF banks,
//! HF generation (inverse filtering, patching) and HF adjustment (envelope gains, limiter, noise, sinusoids).
//! It works on the core's output in the 16-bit sample scale and doubles the sample rate.
use super::bits::{Bits, Vlc};
use super::config::{CPE, SCE};
use super::filterbank::{Dct4, Mdct};
use super::ps::Ps;
use super::tables as t;
use std::f64::consts::PI;
use std::sync::OnceLock;

const ENV_ADJ: usize = 2; // ENVELOPE_ADJUSTMENT_OFFSET
const NOISE_FLOOR_OFFSET: i32 = 6;

fn vlcs() -> &'static [Vlc; 10] {
    static V: OnceLock<[Vlc; 10]> = OnceLock::new();
    V.get_or_init(|| {
        let mut at = 0;
        std::array::from_fn(|i| {
            let n = t::SBR_HUFF_SIZES[i] as usize;
            let off = t::SBR_HUFF_OFFSETS[i] as i32;
            let pairs: Vec<(i32, u8)> = (at..at + n).map(|j| (t::SBR_HUFF[2 * j] as i32 + off, t::SBR_HUFF[2 * j + 1])).collect();
            at += n;
            Vlc::from_lengths(&pairs, 9)
        })
    })
}
const T_ENV_15: usize = 0;
const F_ENV_15: usize = 1;
const T_ENV_BAL_15: usize = 2;
const F_ENV_BAL_15: usize = 3;
const T_ENV_30: usize = 4;
const F_ENV_30: usize = 5;
const T_ENV_BAL_30: usize = 6;
const F_ENV_BAL_30: usize = 7;
const T_NOISE_30: usize = 8;
const T_NOISE_BAL_30: usize = 9;

/// The modulation table of the 32-band synthesis of downsampled SBR (32 × 64).
struct Qmf { syn_ds: Vec<[f32; 2]> }
fn qmf() -> &'static Qmf {
    static Q: OnceLock<Qmf> = OnceLock::new();
    Q.get_or_init(|| {
        let mut syn_ds = Vec::with_capacity(64 * 32);
        for n in 0..64 { for k in 0..32 { let a = PI / 64.0 * (k as f64 + 0.5) * (2.0 * n as f64 - 127.5); syn_ds.push([(a.cos() / 64.0) as f32, (a.sin() / 64.0) as f32]); } }
        Qmf { syn_ds }
    })
}

#[derive(Clone, Copy, PartialEq)]
struct Spectrum { start_freq: i32, stop_freq: i32, xover_band: i32, freq_scale: i32, alter_scale: i32, noise_bands: i32 }
const SPECTRUM_NONE: Spectrum = Spectrum { start_freq: -1, stop_freq: -1, xover_band: -1, freq_scale: -1, alter_scale: -1, noise_bands: -1 };

struct ChData {
    frame_class: u8,
    num_env: usize,
    freq_res: [u8; 9],
    num_noise: usize,
    df_env: [bool; 8],
    df_noise: [bool; 2],
    invf_mode: [[u8; 5]; 2],
    add_harmonic_flag: bool,
    add_harmonic: [bool; 48],
    amp_res: u8,
    env_facs_q: [[i32; 48]; 9],
    env_facs: [[f32; 48]; 9],
    noise_facs_q: [[i32; 5]; 3],
    noise_facs: [[f32; 5]; 3],
    t_env: [i32; 10],
    t_env_num_env_old: i32,
    t_q: [i32; 3],
    e_a: [i32; 2],
    bw_array: [f32; 5],
    /// analysis input history: the last 320 samples, oldest first
    ana: [f32; 320],
    w: Box<[[[[f32; 2]; 32]; 32]; 2]>,
    ypos: usize,
    y: Box<[[[[f32; 2]; 64]; 38]; 2]>,
    g_temp: Box<[[f32; 48]; 42]>,
    q_temp: Box<[[f32; 48]; 42]>,
    s_indexmapped: [[u8; 48]; 9],
    /// synthesis history, newest first
    syn: Box<[f32; 1280]>,
    f_indexnoise: usize,
    f_indexsine: usize,
}

impl ChData {
    fn new() -> ChData {
        ChData {
            frame_class: 0, num_env: 0, freq_res: [0; 9], num_noise: 0, df_env: [false; 8], df_noise: [false; 2], invf_mode: [[0; 5]; 2],
            add_harmonic_flag: false, add_harmonic: [false; 48], amp_res: 0, env_facs_q: [[0; 48]; 9], env_facs: [[0.0; 48]; 9],
            noise_facs_q: [[0; 5]; 3], noise_facs: [[0.0; 5]; 3], t_env: [0; 10], t_env_num_env_old: 0, t_q: [0; 3], e_a: [-1, -1], bw_array: [0.0; 5],
            ana: [0.0; 320], w: Box::new([[[[0.0; 2]; 32]; 32]; 2]), ypos: 0, y: Box::new([[[[0.0; 2]; 64]; 38]; 2]),
            g_temp: Box::new([[0.0; 48]; 42]), q_temp: Box::new([[0.0; 48]; 42]), s_indexmapped: [[0; 48]; 9], syn: Box::new([0.0; 1280]),
            f_indexnoise: 0, f_indexsine: 0,
        }
    }
}

pub struct Sbr {
    /// output at the core's rate (32-band synthesis)
    downsampled: bool,
    /// the fast QMF banks' transforms
    mdct64: Mdct,
    dct64: Dct4,
    sample_rate: u32,
    slots: usize,
    nch: usize,
    start: bool,
    reset: bool,
    ready_for_dequant: bool,
    amp_res_header: u8,
    spectrum: Spectrum,
    limiter_bands: u8,
    limiter_gains: u8,
    interpol_freq: bool,
    smoothing_mode: bool,
    k: [i32; 3],
    kx: [i32; 2],
    m: [i32; 2],
    kx_and_m_pushed: bool,
    n_master: usize,
    f_master: [i32; 49],
    n: [usize; 2],
    f_tablehigh: [i32; 49],
    f_tablelow: [i32; 25],
    n_q: usize,
    f_tablenoise: [i32; 6],
    num_patches: usize,
    patch_num_subbands: [i32; 6],
    patch_start_subband: [i32; 6],
    n_lim: usize,
    f_tablelim: [i32; 30],
    coupling: bool,
    id: u8,
    data: [ChData; 2],
    pub ps: Option<Box<Ps>>,
    pub saw_ps: bool,
    /// SBR headers read so far
    pub headers: u32,
    /// the noise / sine phase must be set from the frame position (after a seek)
    fresh_phase: [bool; 2],
    x_low: Box<[[[f32; 2]; 40]; 32]>,
    x_high: Box<[[[f32; 2]; 40]; 64]>,
    alpha0: [[f32; 2]; 64],
    alpha1: [[f32; 2]; 64],
    e_origmapped: [[f32; 48]; 8],
    q_mapped: [[f32; 48]; 8],
    s_mapped: [[u8; 48]; 8],
    e_curr: [[f32; 48]; 8],
    q_m: [[f32; 48]; 8],
    s_m: [[f32; 48]; 8],
    gain: [[f32; 48]; 8],
    /// X[ch][re/im][slot][band], the synthesis input
    x: Box<[[[[f32; 64]; 38]; 2]; 2]>,
    /// USAC's SBR syntax (up to 8 envelopes, independent frames, inter-TES data)
    usac: bool,
    indep: bool,
    inter_tes: bool,
}

/// lrintf: round half to even, as the C library does
#[inline] fn lrint(x: f32) -> i32 { x.round_ties_even() as i32 }

fn make_bands(bands: &mut [i32], start: i32, stop: i32, num: usize) {
    let base = (stop as f32 / start as f32).powf(1.0 / num as f32);
    let mut prod = start as f32;
    let mut previous = start;
    for k in 0..num - 1 {
        prod *= base;
        let present = lrint(prod);
        bands[k] = present - previous;
        previous = present;
    }
    bands[num - 1] = stop - previous;
}

impl Sbr {
    pub fn new(sample_rate: u32, short: bool, cpe: bool, ps: bool, downsampled: bool) -> Sbr {
        let mut s = Sbr {
            downsampled, mdct64: Mdct::new(64), dct64: Dct4::new(64),
            sample_rate, slots: if short { 15 } else { 16 }, nch: if cpe { 2 } else { 1 }, start: false, reset: false, ready_for_dequant: false, amp_res_header: 0,
            spectrum: SPECTRUM_NONE, limiter_bands: 0, limiter_gains: 0, interpol_freq: false, smoothing_mode: false,
            k: [0; 3], kx: [0; 2], m: [0; 2], kx_and_m_pushed: false, n_master: 0, f_master: [0; 49], n: [0; 2], f_tablehigh: [0; 49], f_tablelow: [0; 25],
            n_q: 0, f_tablenoise: [0; 6], num_patches: 0, patch_num_subbands: [0; 6], patch_start_subband: [0; 6], n_lim: 0, f_tablelim: [0; 30],
            coupling: false, id: if cpe { CPE } else { SCE }, data: [ChData::new(), ChData::new()],
            ps: if ps { Some(Box::new(Ps::new())) } else { None }, saw_ps: false, headers: 0, fresh_phase: [false; 2],
            x_low: Box::new([[[0.0; 2]; 40]; 32]), x_high: Box::new([[[0.0; 2]; 40]; 64]), alpha0: [[0.0; 2]; 64], alpha1: [[0.0; 2]; 64],
            e_origmapped: [[0.0; 48]; 8], q_mapped: [[0.0; 48]; 8], s_mapped: [[0; 48]; 8], e_curr: [[0.0; 48]; 8], q_m: [[0.0; 48]; 8], s_m: [[0.0; 48]; 8], gain: [[0.0; 48]; 8],
            usac: false, indep: false, inter_tes: false,
            x: Box::new([[[[0.0; 64]; 38]; 2]; 2]),
        };
        s.turnoff();
        s
    }

    /// SBR channels (2 for a pair).
    pub fn channels(&self) -> usize { self.nch }

    /// The noise and sine phases get set from the frame position at the next frame.
    pub fn fresh(&mut self) { self.fresh_phase = [true; 2]; }

    /// Pure upsampling until a valid header comes.
    fn turnoff(&mut self) {
        self.start = false;
        self.ready_for_dequant = false;
        self.kx[1] = 32;
        self.m[1] = 0;
        self.data[0].e_a[1] = -1;
        self.data[1].e_a[1] = -1;
        self.spectrum = SPECTRUM_NONE;
    }

    fn make_f_tablelim(&mut self) {
        if self.limiter_bands > 0 {
            const WARP: [f32; 3] = [1.327_151_7, 1.185_092_8, 1.119_871_6];
            let lim = WARP[self.limiter_bands as usize - 1];
            let mut patch_borders = [0i32; 7];
            patch_borders[0] = self.kx[1];
            for k in 1..=self.num_patches { patch_borders[k] = patch_borders[k - 1] + self.patch_num_subbands[k - 1]; }
            let n0 = self.n[0];
            self.f_tablelim[..=n0].copy_from_slice(&self.f_tablelow[..=n0]);
            if self.num_patches > 1 { self.f_tablelim[n0 + 1..n0 + self.num_patches].copy_from_slice(&patch_borders[1..self.num_patches]); }
            let total = self.num_patches + n0;
            self.f_tablelim[..total].sort_unstable();
            let pb = &patch_borders[..=self.num_patches];
            self.n_lim = n0 + self.num_patches - 1;
            let mut out = 0usize;
            let mut inp = 1usize;
            while out < self.n_lim {
                let (vi, vo) = (self.f_tablelim[inp], self.f_tablelim[out]);
                if vi as f32 >= vo as f32 * lim {
                    out += 1;
                    self.f_tablelim[out] = vi;
                    inp += 1;
                } else if vi == vo || !pb.contains(&vi) {
                    inp += 1;
                    self.n_lim -= 1;
                } else if !pb.contains(&vo) {
                    self.f_tablelim[out] = vi;
                    inp += 1;
                    self.n_lim -= 1;
                } else {
                    out += 1;
                    self.f_tablelim[out] = vi;
                    inp += 1;
                }
            }
        } else {
            self.f_tablelim[0] = self.f_tablelow[0];
            self.f_tablelim[1] = self.f_tablelow[self.n[0]];
            self.n_lim = 1;
        }
    }

    fn read_header(&mut self, b: &mut Bits) {
        self.headers += 1;
        let old_limiter = self.limiter_bands;
        let old = self.spectrum;
        self.start = true;
        self.ready_for_dequant = false;
        self.amp_res_header = b.get(1) as u8;
        self.spectrum.start_freq = b.get(4) as i32;
        self.spectrum.stop_freq = b.get(4) as i32;
        self.spectrum.xover_band = b.get(3) as i32;
        b.skip(2);
        let extra1 = b.bit();
        let extra2 = b.bit();
        if extra1 {
            self.spectrum.freq_scale = b.get(2) as i32;
            self.spectrum.alter_scale = b.get(1) as i32;
            self.spectrum.noise_bands = b.get(2) as i32;
        } else {
            self.spectrum.freq_scale = 2;
            self.spectrum.alter_scale = 1;
            self.spectrum.noise_bands = 2;
        }
        if old != self.spectrum { self.reset = true; }
        if extra2 {
            self.limiter_bands = b.get(2) as u8;
            self.limiter_gains = b.get(2) as u8;
            self.interpol_freq = b.bit();
            self.smoothing_mode = b.bit();
        } else {
            self.limiter_bands = 2;
            self.limiter_gains = 2;
            self.interpol_freq = true;
            self.smoothing_mode = true;
        }
        if self.limiter_bands != old_limiter && !self.reset { self.make_f_tablelim(); }
    }

    fn make_f_master(&mut self) -> Result<(), ()> {
        let sp = self.spectrum;
        let row = match self.sample_rate {
            16000 => 0, 22050 => 1, 24000 => 2, 32000 => 3, 44100 | 48000 | 64000 => 4,
            88200 | 96000 | 128000 | 176400 | 192000 => 5, _ => return Err(()),
        };
        let offs = &t::SBR_OFFSET[row * 16..row * 16 + 16];
        let sr = self.sample_rate;
        let temp: u32 = if sr < 32000 { 3000 } else if sr < 64000 { 4000 } else { 5000 };
        let start_min = (((temp << 7) + (sr >> 1)) / sr) as i32;
        let stop_min = (((temp << 8) + (sr >> 1)) / sr) as i32;
        self.k[0] = start_min + offs[sp.start_freq as usize] as i32;
        if sp.stop_freq < 14 {
            self.k[2] = stop_min;
            let mut stop_dk = [0i32; 13];
            make_bands(&mut stop_dk, stop_min, 64, 13);
            stop_dk.sort_unstable();
            for k in 0..sp.stop_freq as usize { self.k[2] += stop_dk[k]; }
        } else if sp.stop_freq == 14 {
            self.k[2] = 2 * self.k[0];
        } else {
            self.k[2] = 3 * self.k[0];
        }
        self.k[2] = self.k[2].min(64);
        let max_qmf = if sr <= 32000 { 48 } else if sr == 44100 { 35 } else { 32 };
        if self.k[2] - self.k[0] > max_qmf || self.k[0] <= 0 { return Err(()); }
        let check = |n: i32, xover: i32| n > 0 && xover < n;
        if sp.freq_scale == 0 {
            let dk = sp.alter_scale + 1;
            let n_master = (((self.k[2] - self.k[0] + (dk & 2)) >> dk) << 1) as i32;
            if !check(n_master, sp.xover_band) || n_master > 48 { return Err(()); }
            self.n_master = n_master as usize;
            for k in 1..=self.n_master { self.f_master[k] = dk; }
            let k2diff = self.k[2] - self.k[0] - n_master * dk;
            if k2diff < 0 {
                self.f_master[1] -= 1;
                self.f_master[2] -= (k2diff < -1) as i32;
            } else if k2diff != 0 {
                self.f_master[self.n_master] += 1;
            }
            self.f_master[0] = self.k[0];
            for k in 1..=self.n_master { self.f_master[k] += self.f_master[k - 1]; }
        } else {
            let half_bands = 7 - sp.freq_scale;
            let two_regions = 49 * self.k[2] > 110 * self.k[0];
            self.k[1] = if two_regions { 2 * self.k[0] } else { self.k[2] };
            let num_bands_0 = lrint(half_bands as f32 * (self.k[1] as f32 / self.k[0] as f32).log2()) * 2;
            if num_bands_0 <= 0 || num_bands_0 > 48 { return Err(()); }
            let nb0 = num_bands_0 as usize;
            let mut vk0 = [0i32; 49];
            make_bands(&mut vk0[1..], self.k[0], self.k[1], nb0);
            vk0[1..=nb0].sort_unstable();
            let vdk0_max = vk0[nb0];
            vk0[0] = self.k[0];
            for k in 1..=nb0 {
                if vk0[k] <= 0 { return Err(()); }
                vk0[k] += vk0[k - 1];
            }
            if two_regions {
                let invwarp: f32 = if sp.alter_scale != 0 { 0.769_230_77 } else { 1.0 };
                let num_bands_1 = lrint(half_bands as f32 * invwarp * (self.k[2] as f32 / self.k[1] as f32).log2()) * 2;
                if num_bands_1 <= 0 || num_bands_1 as usize + nb0 > 48 { return Err(()); }
                let nb1 = num_bands_1 as usize;
                let mut vk1 = [0i32; 49];
                make_bands(&mut vk1[1..], self.k[1], self.k[2], nb1);
                let vdk1_min = *vk1[1..=nb1].iter().min().unwrap();
                if vdk1_min < vdk0_max {
                    vk1[1..=nb1].sort_unstable();
                    let change = (vdk0_max - vk1[1]).min((vk1[nb1] - vk1[1]) >> 1);
                    vk1[1] += change;
                    vk1[nb1] -= change;
                }
                vk1[1..=nb1].sort_unstable();
                vk1[0] = self.k[1];
                for k in 1..=nb1 {
                    if vk1[k] <= 0 { return Err(()); }
                    vk1[k] += vk1[k - 1];
                }
                let n_master = nb0 + nb1;
                if !check(n_master as i32, sp.xover_band) { return Err(()); }
                self.n_master = n_master;
                self.f_master[..=nb0].copy_from_slice(&vk0[..=nb0]);
                self.f_master[nb0 + 1..=nb0 + nb1].copy_from_slice(&vk1[1..=nb1]);
            } else {
                if !check(nb0 as i32, sp.xover_band) { return Err(()); }
                self.n_master = nb0;
                self.f_master[..=nb0].copy_from_slice(&vk0[..=nb0]);
            }
        }
        Ok(())
    }

    fn calc_npatches(&mut self) -> Result<(), ()> {
        let (mut last_k, mut last_msb) = (-1i32, -1i32);
        let mut sb;
        let mut msb = self.k[0];
        let mut usb = self.kx[1];
        let goal_sb = (((1000u32 << 11) + (self.sample_rate >> 1)) / self.sample_rate) as i32;
        self.num_patches = 0;
        let mut k: i32 = if goal_sb < self.kx[1] + self.m[1] {
            let mut k = 0usize;
            while k < self.n_master && self.f_master[k] < goal_sb { k += 1; }
            k as i32
        } else { self.n_master as i32 };
        loop {
            let mut odd;
            if k == last_k && msb == last_msb { return Err(()); }
            last_k = k;
            last_msb = msb;
            let mut i = k;
            loop {
                if i < 0 { return Err(()); }
                sb = self.f_master[i as usize];
                odd = (sb + self.k[0]) & 1;
                if !(sb > self.k[0] - 1 + msb - odd) { break; }
                i -= 1;
            }
            if self.num_patches > 5 { return Err(()); }
            let np = self.num_patches;
            self.patch_num_subbands[np] = (sb - usb).max(0);
            self.patch_start_subband[np] = self.k[0] - odd - self.patch_num_subbands[np];
            if self.patch_num_subbands[np] > 0 {
                usb = sb;
                msb = sb;
                self.num_patches += 1;
            } else {
                msb = self.kx[1];
            }
            if self.f_master[k as usize] - sb < 3 { k = self.n_master as i32; }
            if sb == self.kx[1] + self.m[1] { break; }
        }
        if self.num_patches > 1 && self.patch_num_subbands[self.num_patches - 1] < 3 { self.num_patches -= 1; }
        Ok(())
    }

    fn make_f_derived(&mut self) -> Result<(), ()> {
        let xover = self.spectrum.xover_band as usize;
        if xover > self.n_master { return Err(()); }
        self.n[1] = self.n_master - xover;
        self.n[0] = (self.n[1] + 1) >> 1;
        self.f_tablehigh[..=self.n[1]].copy_from_slice(&self.f_master[xover..=xover + self.n[1]]);
        self.m[1] = self.f_tablehigh[self.n[1]] - self.f_tablehigh[0];
        self.kx[1] = self.f_tablehigh[0];
        if self.kx[1] + self.m[1] > 64 || self.kx[1] > 32 || self.m[1] > 48 { return Err(()); }
        self.f_tablelow[0] = self.f_tablehigh[0];
        let temp = self.n[1] & 1;
        for k in 1..=self.n[0] { self.f_tablelow[k] = self.f_tablehigh[2 * k - temp]; }
        self.n_q = (lrint(self.spectrum.noise_bands as f32 * (self.k[2] as f32 / self.kx[1] as f32).log2())).max(1) as usize;
        if self.n_q > 5 { self.n_q = 1; return Err(()); }
        self.f_tablenoise[0] = self.f_tablelow[0];
        let mut temp = 0usize;
        for k in 1..=self.n_q {
            temp += (self.n[0] - temp) / (self.n_q + 1 - k);
            self.f_tablenoise[k] = self.f_tablelow[temp];
        }
        self.calc_npatches()?;
        self.make_f_tablelim();
        self.data[0].f_indexnoise = 0;
        self.data[1].f_indexnoise = 0;
        Ok(())
    }

    fn do_reset(&mut self) {
        if self.make_f_master().is_err() || self.make_f_derived().is_err() { self.turnoff(); }
    }

    fn read_grid(&mut self, b: &mut Bits, ch: usize) -> Result<(), ()> {
        let slots = self.slots as i32;
        let d = &mut self.data[ch];
        let mut pointer = 0i32;
        let mut abs_bord_trail = slots;
        let num_env_old = d.num_env;
        d.freq_res[0] = d.freq_res[d.num_env];
        d.amp_res = self.amp_res_header;
        d.t_env_num_env_old = d.t_env[num_env_old];
        let class = b.get(2) as u8;
        const CEIL_LOG2: [u32; 9] = [0, 1, 2, 2, 3, 3, 3, 3, 4];
        let max_env = if self.usac { 8 } else { 5 };
        match class {
            0 => {
                let num_env = 1usize << b.get(2);
                if num_env > max_env { return Err(()); }
                d.num_env = num_env;
                if num_env == 1 { d.amp_res = 0; }
                d.t_env[0] = 0;
                d.t_env[num_env] = abs_bord_trail;
                abs_bord_trail = (abs_bord_trail + (num_env as i32 >> 1)) / num_env as i32;
                for i in 0..num_env - 1 { d.t_env[i + 1] = d.t_env[i] + abs_bord_trail; }
                d.freq_res[1] = b.get(1) as u8;
                for i in 1..num_env { d.freq_res[i + 1] = d.freq_res[1]; }
            }
            1 => {
                abs_bord_trail += b.get(2) as i32;
                let num_rel_trail = b.get(2) as usize;
                d.num_env = num_rel_trail + 1;
                d.t_env[0] = 0;
                d.t_env[d.num_env] = abs_bord_trail;
                for i in (1..=num_rel_trail).rev() { d.t_env[i] = d.t_env[i + 1] - 2 * b.get(2) as i32 - 2; }
                pointer = b.get(CEIL_LOG2[d.num_env]) as i32;
                for i in 0..d.num_env { d.freq_res[d.num_env - i] = b.get(1) as u8; }
            }
            2 => {
                d.t_env[0] = b.get(2) as i32;
                let num_rel_lead = b.get(2) as usize;
                d.num_env = num_rel_lead + 1;
                d.t_env[d.num_env] = abs_bord_trail;
                for i in 0..num_rel_lead { d.t_env[i + 1] = d.t_env[i] + 2 * b.get(2) as i32 + 2; }
                pointer = b.get(CEIL_LOG2[d.num_env]) as i32;
                for i in 0..d.num_env { d.freq_res[i + 1] = b.get(1) as u8; }
            }
            _ => {
                d.t_env[0] = b.get(2) as i32;
                abs_bord_trail += b.get(2) as i32;
                let num_rel_lead = b.get(2) as usize;
                let num_rel_trail = b.get(2) as usize;
                let num_env = num_rel_lead + num_rel_trail + 1;
                if num_env > max_env { return Err(()); }
                d.num_env = num_env;
                d.t_env[num_env] = abs_bord_trail;
                for i in 0..num_rel_lead { d.t_env[i + 1] = d.t_env[i] + 2 * b.get(2) as i32 + 2; }
                for i in (num_env - num_rel_trail..num_env).rev() { d.t_env[i] = d.t_env[i + 1] - 2 * b.get(2) as i32 - 2; }
                pointer = b.get(CEIL_LOG2[num_env]) as i32;
                for i in 0..num_env { d.freq_res[i + 1] = b.get(1) as u8; }
            }
        }
        d.frame_class = class;
        if pointer > d.num_env as i32 + 1 { return Err(()); }
        for i in 1..=d.num_env { if d.t_env[i - 1] >= d.t_env[i] { return Err(()); } }
        if d.t_env[d.num_env] > 19 || d.t_env[0] < 0 { return Err(()); }
        d.num_noise = (d.num_env > 1) as usize + 1;
        d.t_q[0] = d.t_env[0];
        d.t_q[d.num_noise] = d.t_env[d.num_env];
        if d.num_noise > 1 {
            let ne = d.num_env as i32;
            let idx = if class == 0 { ne >> 1 } else if class & 1 == 1 { ne - (pointer - 1).max(1) } else if pointer == 0 { 1 } else if pointer == 1 { ne - 1 } else { pointer - 1 };
            if idx < 0 || idx > ne { return Err(()); }
            d.t_q[1] = d.t_env[idx as usize];
        }
        d.e_a[0] = -((d.e_a[1] != num_env_old as i32) as i32);
        d.e_a[1] = -1;
        if class & 1 == 1 && pointer != 0 {
            d.e_a[1] = d.num_env as i32 + 1 - pointer;
        } else if class == 2 && pointer > 1 {
            d.e_a[1] = pointer - 1;
        }
        Ok(())
    }

    fn copy_grid(&mut self) {
        let [src, dst] = &mut self.data;
        dst.freq_res[0] = dst.freq_res[dst.num_env];
        dst.t_env_num_env_old = dst.t_env[dst.num_env];
        dst.e_a[0] = -((dst.e_a[1] != dst.num_env as i32) as i32);
        dst.freq_res[1..].copy_from_slice(&src.freq_res[1..]);
        dst.t_env = src.t_env;
        dst.t_q = src.t_q;
        dst.num_env = src.num_env;
        dst.amp_res = src.amp_res;
        dst.num_noise = src.num_noise;
        dst.frame_class = src.frame_class;
        dst.e_a[1] = src.e_a[1];
    }

    fn read_dtdf(&mut self, b: &mut Bits, ch: usize) {
        // an independent USAC frame codes its first envelope and noise floor in frequency
        let first = (self.usac && self.indep) as usize;
        let d = &mut self.data[ch];
        if first == 1 { d.df_env[0] = false; d.df_noise[0] = false; }
        for i in first..d.num_env { d.df_env[i] = b.bit(); }
        for i in first..d.num_noise { d.df_noise[i] = b.bit(); }
    }

    fn read_invf(&mut self, b: &mut Bits, ch: usize) {
        let d = &mut self.data[ch];
        d.invf_mode[1] = d.invf_mode[0];
        for i in 0..self.n_q { d.invf_mode[0][i] = b.get(2) as u8; }
    }

    fn read_envelope(&mut self, b: &mut Bits, ch: usize) -> Result<(), ()> {
        let v = vlcs();
        let coupled = self.coupling && ch == 1;
        let delta = if coupled { 2 } else { 1 };
        let odd = (self.n[1] & 1) as usize;
        let ites = self.usac && self.inter_tes;
        let d = &mut self.data[ch];
        let (bits, th, fh) = if coupled {
            if d.amp_res != 0 { (5, T_ENV_BAL_30, F_ENV_BAL_30) } else { (6, T_ENV_BAL_15, F_ENV_BAL_15) }
        } else if d.amp_res != 0 { (6, T_ENV_30, F_ENV_30) } else { (7, T_ENV_15, F_ENV_15) };
        let (th, fh) = (&v[th], &v[fh]);
        for i in 0..d.num_env {
            let nb = self.n[d.freq_res[i + 1] as usize];
            if d.df_env[i] {
                for j in 0..nb {
                    let k = if d.freq_res[i + 1] == d.freq_res[i] { j } else if d.freq_res[i + 1] != 0 { (j + odd) >> 1 } else if j > 0 { 2 * j - odd } else { 0 };
                    let val = d.env_facs_q[i][k] + delta * th.read(b).ok_or(())?;
                    if !(0..=127).contains(&val) { return Err(()); }
                    d.env_facs_q[i + 1][j] = val;
                }
            } else {
                d.env_facs_q[i + 1][0] = delta * b.get(bits) as i32;
                for j in 1..nb {
                    let val = d.env_facs_q[i + 1][j - 1] + delta * fh.read(b).ok_or(())?;
                    if !(0..=127).contains(&val) { return Err(()); }
                    d.env_facs_q[i + 1][j] = val;
                }
            }
            // inter-TES (USAC): bs_temp_shape and its mode, read and not applied
            if ites && b.bit() { b.skip(2); }
        }
        d.env_facs_q[0] = d.env_facs_q[d.num_env];
        Ok(())
    }

    fn read_noise(&mut self, b: &mut Bits, ch: usize) -> Result<(), ()> {
        let v = vlcs();
        let coupled = self.coupling && ch == 1;
        let delta = if coupled { 2 } else { 1 };
        let (th, fh) = if coupled { (&v[T_NOISE_BAL_30], &v[F_ENV_BAL_30]) } else { (&v[T_NOISE_30], &v[F_ENV_30]) };
        let n_q = self.n_q;
        let d = &mut self.data[ch];
        for i in 0..d.num_noise {
            if d.df_noise[i] {
                for j in 0..n_q {
                    let val = d.noise_facs_q[i][j] + delta * th.read(b).ok_or(())?;
                    if !(0..=30).contains(&val) { return Err(()); }
                    d.noise_facs_q[i + 1][j] = val;
                }
            } else {
                d.noise_facs_q[i + 1][0] = delta * b.get(5) as i32;
                for j in 1..n_q {
                    let val = d.noise_facs_q[i + 1][j - 1] + delta * fh.read(b).ok_or(())?;
                    if !(0..=30).contains(&val) { return Err(()); }
                    d.noise_facs_q[i + 1][j] = val;
                }
            }
        }
        d.noise_facs_q[0] = d.noise_facs_q[d.num_noise];
        Ok(())
    }

    fn read_harmonics(&mut self, b: &mut Bits, ch: usize) {
        let n1 = self.n[1];
        let d = &mut self.data[ch];
        d.add_harmonic_flag = b.bit();
        if d.add_harmonic_flag { for i in 0..n1 { d.add_harmonic[i] = b.bit(); } }
    }

    fn read_data(&mut self, b: &mut Bits, el: u8) -> Result<(), ()> {
        self.ready_for_dequant = true;
        self.id = el;
        if el == CPE {
            if b.bit() { b.skip(8); }
            self.coupling = b.bit();
            if self.coupling {
                self.read_grid(b, 0)?;
                self.copy_grid();
                self.read_dtdf(b, 0);
                self.read_dtdf(b, 1);
                self.read_invf(b, 0);
                self.data[1].invf_mode[1] = self.data[1].invf_mode[0];
                self.data[1].invf_mode[0] = self.data[0].invf_mode[0];
                self.read_envelope(b, 0)?;
                self.read_noise(b, 0)?;
                self.read_envelope(b, 1)?;
                self.read_noise(b, 1)?;
            } else {
                self.read_grid(b, 0)?;
                self.read_grid(b, 1)?;
                self.read_dtdf(b, 0);
                self.read_dtdf(b, 1);
                self.read_invf(b, 0);
                self.read_invf(b, 1);
                self.read_envelope(b, 0)?;
                self.read_envelope(b, 1)?;
                self.read_noise(b, 0)?;
                self.read_noise(b, 1)?;
            }
            self.read_harmonics(b, 0);
            self.read_harmonics(b, 1);
        } else {
            if b.bit() { b.skip(4); }
            self.coupling = false;
            self.read_grid(b, 0)?;
            self.read_dtdf(b, 0);
            self.read_invf(b, 0);
            self.read_envelope(b, 0)?;
            self.read_noise(b, 0)?;
            self.read_harmonics(b, 0);
        }
        if b.bit() {
            // extended data: parametric stereo, or something to skip
            let mut left = b.get(4) as i64;
            if left == 15 { left += b.get(8) as i64; }
            left *= 8;
            while left > 7 {
                left -= 2;
                let id = b.get(2);
                if id == 2 && self.ps.is_some() {
                    let ps = self.ps.as_mut().unwrap();
                    let used = ps.read(b, left as usize);
                    left -= used as i64;
                    if ps.start { self.saw_ps = true; }
                } else {
                    b.skip(left.max(0) as usize);
                    left = 0;
                }
            }
            if left > 0 { b.skip(left as usize); }
        }
        Ok(())
    }

    /// UsacSbrData() (ISO/IEC 23003-3 Tables 40–44) for `nch` channels: SbrInfo and the header (or its
    /// configured default) when sent, then the frame data. `dflt` is the config's SbrDfltHeader as (start, stop,
    /// freq_scale, alter_scale, noise_bands, limiter_bands, limiter_gains, interpol_freq, smoothing_mode).
    /// Harmonic SBR's patching fields and inter-TES data are read but the plain patching and no temporal
    /// shaping are used; PVC and pre-flattening aren't supported (false: the frame can't be read on).
    #[allow(clippy::too_many_arguments)]
    pub fn decode_usac(&mut self, b: &mut Bits, nch: usize, indep: bool, harmonic: bool, inter_tes: bool, pvc: bool, dflt: [u8; 9]) -> bool {
        self.usac = true;
        self.indep = indep;
        self.inter_tes = inter_tes;
        self.reset = false;
        self.kx[0] = self.kx[1];
        self.m[0] = self.m[1];
        self.kx_and_m_pushed = true;
        let (info, header) = if indep { (true, true) } else { let i = b.bit(); (i, i && b.bit()) };
        if info {
            self.amp_res_header = b.get(1) as u8;
            let xover = b.get(4) as i32;
            b.skip(1); // bs_sbr_preprocessing
            if pvc && b.get(2) != 0 && nch == 1 { self.turnoff(); return false; }
            if xover != self.spectrum.xover_band { self.spectrum.xover_band = xover; self.reset = true; }
        }
        if header {
            self.headers += 1;
            let old = self.spectrum;
            let old_limiter = self.limiter_bands;
            if b.bit() {
                self.spectrum.start_freq = dflt[0] as i32;
                self.spectrum.stop_freq = dflt[1] as i32;
                self.spectrum.freq_scale = dflt[2] as i32;
                self.spectrum.alter_scale = dflt[3] as i32;
                self.spectrum.noise_bands = dflt[4] as i32;
                self.limiter_bands = dflt[5];
                self.limiter_gains = dflt[6];
                self.interpol_freq = dflt[7] != 0;
                self.smoothing_mode = dflt[8] != 0;
            } else {
                self.spectrum.start_freq = b.get(4) as i32;
                self.spectrum.stop_freq = b.get(4) as i32;
                let extra1 = b.bit();
                let extra2 = b.bit();
                if extra1 {
                    self.spectrum.freq_scale = b.get(2) as i32;
                    self.spectrum.alter_scale = b.get(1) as i32;
                    self.spectrum.noise_bands = b.get(2) as i32;
                } else {
                    self.spectrum.freq_scale = 2;
                    self.spectrum.alter_scale = 1;
                    self.spectrum.noise_bands = 2;
                }
                if extra2 {
                    self.limiter_bands = b.get(2) as u8;
                    self.limiter_gains = b.get(2) as u8;
                    self.interpol_freq = b.bit();
                    self.smoothing_mode = b.bit();
                } else {
                    self.limiter_bands = 2;
                    self.limiter_gains = 2;
                    self.interpol_freq = true;
                    self.smoothing_mode = true;
                }
            }
            if old != self.spectrum || !self.start { self.reset = true; }
            self.start = true;
            if self.limiter_bands != old_limiter && !self.reset { self.make_f_tablelim(); }
        }
        if self.reset { self.do_reset(); }
        if !self.start { return false; }
        if self.read_usac_data(b, nch, harmonic).is_err() { self.turnoff(); return false; }
        true
    }

    fn read_usac_data(&mut self, b: &mut Bits, nch: usize, harmonic: bool) -> Result<(), ()> {
        self.ready_for_dequant = true;
        // sbrPatchingMode, sbrOversamplingFlag, sbrPitchInBins
        let patching = |b: &mut Bits| { if !b.bit() { b.skip(1); if b.bit() { b.skip(7); } } };
        if nch == 2 {
            self.id = CPE;
            self.coupling = b.bit();
            if harmonic { patching(b); if !self.coupling { patching(b); } }
            if self.coupling {
                self.read_grid(b, 0)?;
                self.copy_grid();
                self.read_dtdf(b, 0);
                self.read_dtdf(b, 1);
                self.read_invf(b, 0);
                self.data[1].invf_mode[1] = self.data[1].invf_mode[0];
                self.data[1].invf_mode[0] = self.data[0].invf_mode[0];
                self.read_envelope(b, 0)?;
                self.read_noise(b, 0)?;
                self.read_envelope(b, 1)?;
                self.read_noise(b, 1)?;
            } else {
                self.read_grid(b, 0)?;
                self.read_grid(b, 1)?;
                self.read_dtdf(b, 0);
                self.read_dtdf(b, 1);
                self.read_invf(b, 0);
                self.read_invf(b, 1);
                self.read_envelope(b, 0)?;
                self.read_envelope(b, 1)?;
                self.read_noise(b, 0)?;
                self.read_noise(b, 1)?;
            }
            self.read_harmonics(b, 0);
            self.read_harmonics(b, 1);
        } else {
            self.id = SCE;
            self.coupling = false;
            if harmonic { patching(b); }
            self.read_grid(b, 0)?;
            self.read_dtdf(b, 0);
            self.read_invf(b, 0);
            self.read_envelope(b, 0)?;
            self.read_noise(b, 0)?;
            self.read_harmonics(b, 0);
        }
        Ok(())
    }

    /// One SBR extension payload (the reader is just past its 4-bit type). `frame` is the absolute frame index.
    pub fn decode_extension(&mut self, b: &mut Bits, crc: bool, el: u8, _frame: u64) {
        self.reset = false;
        if crc { b.skip(10); }
        self.kx[0] = self.kx[1];
        self.m[0] = self.m[1];
        self.kx_and_m_pushed = true;
        if b.bit() { self.read_header(b); }
        if self.reset { self.do_reset(); }
        if self.start && self.read_data(b, el).is_err() { self.turnoff(); }
    }

    fn dequant(&mut self, el: u8) {
        #[inline] fn exp2i(x: i32) -> f32 { 2f32.powi(x) }
        const EXP2_TAB: [f64; 2] = [1.0, std::f64::consts::SQRT_2];
        if el == CPE && self.coupling {
            let [d0, d1] = &mut self.data;
            let pan_offset = if d0.amp_res != 0 { 12 } else { 24 };
            for e in 1..=d0.num_env {
                for k in 0..self.n[d0.freq_res[e] as usize] {
                    let (q0, q1) = (d0.env_facs_q[e][k], d1.env_facs_q[e][k]);
                    let (mut temp1, temp2) = if d0.amp_res != 0 {
                        (exp2i(q0 + 7), exp2i(pan_offset - q1))
                    } else {
                        ((exp2i((q0 >> 1) + 7) as f64 * EXP2_TAB[(q0 & 1) as usize]) as f32,
                         (exp2i((pan_offset - q1) >> 1) as f64 * EXP2_TAB[((pan_offset - q1) & 1) as usize]) as f32)
                    };
                    if temp1 > 1e20 { temp1 = 1.0; }
                    let fac = temp1 / (1.0 + temp2);
                    d0.env_facs[e][k] = fac;
                    d1.env_facs[e][k] = fac * temp2;
                }
            }
            for e in 1..=d0.num_noise {
                for k in 0..self.n_q {
                    let temp1 = exp2i(NOISE_FLOOR_OFFSET - d0.noise_facs_q[e][k] + 1);
                    let temp2 = exp2i(12 - d1.noise_facs_q[e][k]);
                    let fac = temp1 / (1.0 + temp2);
                    d0.noise_facs[e][k] = fac;
                    d1.noise_facs[e][k] = fac * temp2;
                }
            }
        } else {
            for ch in 0..if el == CPE { 2 } else { 1 } {
                let d = &mut self.data[ch];
                for e in 1..=d.num_env {
                    for k in 0..self.n[d.freq_res[e] as usize] {
                        let q = d.env_facs_q[e][k];
                        let mut v = if d.amp_res != 0 { exp2i(q + 6) } else { (exp2i((q >> 1) + 6) as f64 * EXP2_TAB[(q & 1) as usize]) as f32 };
                        if v > 1e20 { v = 1.0; }
                        d.env_facs[e][k] = v;
                    }
                }
                for e in 1..=d.num_noise {
                    for k in 0..self.n_q { d.noise_facs[e][k] = exp2i(NOISE_FLOOR_OFFSET - d.noise_facs_q[e][k]); }
                }
            }
        }
    }

    /// The 32-band analysis QMF bank: W(k) = Σ u(n)·2·exp(iπ/64·(k + ½)(2n − ½)), through a 64-point IMDCT.
    fn analysis(&mut self, ch: usize, input: &[f32]) {
        let w = &t::QMF_WINDOW_DS;
        let nb = self.slots * 2;
        let d = &mut self.data[ch];
        let buf = d.ypos;
        let mut z = [0f32; 128];
        let mut full = [0f32; 128];
        for l in 0..nb {
            d.ana.copy_within(32.., 0);
            d.ana[288..].copy_from_slice(&input[l * 32..l * 32 + 32]);
            // z[n] = x[n]·c[2n] with x newest first; u[n] = Σ z[n + 64j]
            for n in 0..64 {
                let mut s = 0f32;
                for j in 0..5 { let i = n + 64 * j; s += d.ana[319 - i] * w[i]; }
                z[n] = s;
            }
            z[64] = z[0];
            z[65] = z[1];
            let mut k = 1;
            while k < 31 {
                z[64 + 2 * k] = -z[64 - k];
                z[64 + 2 * k + 1] = z[k + 1];
                z[64 + 2 * k + 2] = -z[63 - k];
                z[64 + 2 * k + 3] = z[k + 2];
                k += 2;
            }
            z[126] = -z[33];
            z[127] = z[32];
            self.mdct64.inverse(&z[64..128], &mut full);
            let o = &full[32..96];
            let wr = &mut d.w[buf][l];
            let mut k = 0;
            while k < 32 {
                wr[k] = [-o[63 - k] * 128.0, o[k] * 128.0];
                wr[k + 1] = [-o[62 - k] * 128.0, o[k + 1] * 128.0];
                k += 2;
            }
        }
    }

    /// The 64-band synthesis QMF bank: v(n) = Re Σ X(k)·exp(iπ/128·(k + ½)(2n − 255))/64, through two 64-point
    /// DCT-IVs (the sine part as a DCT-IV of the reversed input with alternating signs).
    fn synthesis(&mut self, ch: usize, out: &mut [f32]) {
        if self.downsampled { return self.synthesis_ds(ch, out); }
        let c = &t::QMF_WINDOW_US;
        let nb = self.slots * 2;
        let xr = &self.x[ch];
        let d = &mut self.data[ch];
        let mut a = [0f32; 64];
        let mut b = [0f32; 64];
        let mut rev = [0f32; 64];
        for l in 0..nb {
            d.syn.copy_within(0..1280 - 128, 128);
            self.dct64.run(&xr[0][l], &mut a);
            for k in 0..64 { rev[k] = xr[1][l][63 - k]; }
            self.dct64.run(&rev, &mut b);
            const S: f32 = 1.0 / 64.0;
            for n in 0..64 {
                let dst = if n & 1 == 0 { b[n] } else { -b[n] };
                d.syn[n] = -(a[n] - dst) * S;
                d.syn[127 - n] = (a[n] + dst) * S;
            }
            let o = &mut out[l * 64..l * 64 + 64];
            for j in 0..64 {
                let mut s = 0f32;
                for i in 0..5 {
                    s += d.syn[256 * i + j] * c[128 * i + j];
                    s += d.syn[256 * i + 192 + j] * c[128 * i + 64 + j];
                }
                o[j] = s;
            }
        }
    }

    /// Downsampled SBR (output at the core's rate): 32 bands, the window's even coefficients.
    fn synthesis_ds(&mut self, ch: usize, out: &mut [f32]) {
        let q = qmf();
        let c = &t::QMF_WINDOW_DS;
        let nb = self.slots * 2;
        let xr = &self.x[ch];
        let d = &mut self.data[ch];
        for l in 0..nb {
            d.syn.copy_within(0..640 - 64, 64);
            for n in 0..64 {
                let row = &q.syn_ds[n * 32..n * 32 + 32];
                let mut s = 0f32;
                for k in 0..32 { s += xr[0][l][k] * row[k][0] - xr[1][l][k] * row[k][1]; }
                d.syn[n] = s;
            }
            let o = &mut out[l * 32..l * 32 + 32];
            for j in 0..32 {
                let mut s = 0f32;
                for i in 0..5 {
                    s += d.syn[128 * i + j] * c[64 * i + j];
                    s += d.syn[128 * i + 96 + j] * c[64 * i + 32 + j];
                }
                o[j] = s;
            }
        }
    }

    fn lf_gen(&mut self, ch: usize) {
        let i_f = self.slots * 2;
        let d = &self.data[ch];
        let buf = d.ypos;
        for k in 0..32 { for i in 0..40 { self.x_low[k][i] = [0.0; 2]; } }
        for k in 0..self.kx[1] as usize {
            for i in 8..i_f + 8 { self.x_low[k][i] = d.w[buf][i - 8][k]; }
        }
        let other = 1 - buf;
        for k in 0..self.kx[0] as usize {
            for i in 0..8 { self.x_low[k][i] = d.w[other][i + i_f - 8][k]; }
        }
    }

    fn inverse_filter(&mut self) {
        for k in 0..(self.k[0].clamp(0, 32) as usize) {
            let x = &self.x_low[k];
            // autocorrelation
            let mut real_sum2 = x[0][0] * x[2][0] + x[0][1] * x[2][1];
            let mut imag_sum2 = x[0][0] * x[2][1] - x[0][1] * x[2][0];
            let (mut real_sum1, mut imag_sum1, mut real_sum0) = (0f32, 0f32, 0f32);
            for i in 1..38 {
                real_sum0 += x[i][0] * x[i][0] + x[i][1] * x[i][1];
                real_sum1 += x[i][0] * x[i + 1][0] + x[i][1] * x[i + 1][1];
                imag_sum1 += x[i][0] * x[i + 1][1] - x[i][1] * x[i + 1][0];
                real_sum2 += x[i][0] * x[i + 2][0] + x[i][1] * x[i + 2][1];
                imag_sum2 += x[i][0] * x[i + 2][1] - x[i][1] * x[i + 2][0];
            }
            let mut phi = [[[0f32; 2]; 2]; 3];
            phi[0][1] = [real_sum2, imag_sum2];
            phi[2][1][0] = real_sum0 + x[0][0] * x[0][0] + x[0][1] * x[0][1];
            phi[1][0][0] = real_sum0 + x[38][0] * x[38][0] + x[38][1] * x[38][1];
            phi[1][1] = [real_sum1 + x[0][0] * x[1][0] + x[0][1] * x[1][1], imag_sum1 + x[0][0] * x[1][1] - x[0][1] * x[1][0]];
            phi[0][0] = [real_sum1 + x[38][0] * x[39][0] + x[38][1] * x[39][1], imag_sum1 + x[38][0] * x[39][1] - x[38][1] * x[39][0]];
            let dk = phi[2][1][0] * phi[1][0][0] - (phi[1][1][0] * phi[1][1][0] + phi[1][1][1] * phi[1][1][1]) / 1.000001;
            let (a1, a0) = (&mut self.alpha1[k], &mut self.alpha0[k]);
            if dk == 0.0 {
                *a1 = [0.0; 2];
            } else {
                let tr = phi[0][0][0] * phi[1][1][0] - phi[0][0][1] * phi[1][1][1] - phi[0][1][0] * phi[1][0][0];
                let ti = phi[0][0][0] * phi[1][1][1] + phi[0][0][1] * phi[1][1][0] - phi[0][1][1] * phi[1][0][0];
                *a1 = [tr / dk, ti / dk];
            }
            if phi[1][0][0] == 0.0 {
                *a0 = [0.0; 2];
            } else {
                let tr = phi[0][0][0] + a1[0] * phi[1][1][0] + a1[1] * phi[1][1][1];
                let ti = phi[0][0][1] + a1[1] * phi[1][1][0] - a1[0] * phi[1][1][1];
                *a0 = [-tr / phi[1][0][0], -ti / phi[1][0][0]];
            }
            if a1[0] * a1[0] + a1[1] * a1[1] >= 16.0 || a0[0] * a0[0] + a0[1] * a0[1] >= 16.0 {
                *a1 = [0.0; 2];
                *a0 = [0.0; 2];
            }
        }
    }

    fn chirp(&mut self, ch: usize) {
        const BW: [f32; 4] = [0.0, 0.75, 0.9, 0.98];
        let d = &mut self.data[ch];
        for i in 0..self.n_q {
            let mut new_bw = if d.invf_mode[0][i] + d.invf_mode[1][i] == 1 { 0.6 } else { BW[d.invf_mode[0][i] as usize] };
            if new_bw < d.bw_array[i] { new_bw = 0.75 * new_bw + 0.25 * d.bw_array[i]; } else { new_bw = 0.90625 * new_bw + 0.09375 * d.bw_array[i]; }
            d.bw_array[i] = if new_bw < 0.015625 { 0.0 } else { new_bw };
        }
    }

    fn hf_gen(&mut self, ch: usize) -> Result<(), ()> {
        let d = &self.data[ch];
        let (start, end) = (2 * d.t_env[0] as usize + ENV_ADJ, 2 * d.t_env[d.num_env] as usize + ENV_ADJ);
        let mut k = self.kx[1] as usize;
        let mut g: i32 = 0;
        for j in 0..self.num_patches {
            for x in 0..self.patch_num_subbands[j] as usize {
                let p = (self.patch_start_subband[j] as usize) + x;
                while g <= self.n_q as i32 && k as i32 >= self.f_tablenoise[g as usize] { g += 1; }
                g -= 1;
                if g < 0 || k >= 64 || p >= 32 { return Err(()); }
                let bw = d.bw_array[g as usize];
                let (a0, a1) = (self.alpha0[p], self.alpha1[p]);
                let alpha = [a1[0] * bw * bw, a1[1] * bw * bw, a0[0] * bw, a0[1] * bw];
                let xl = &self.x_low[p];
                let xh = &mut self.x_high[k];
                for i in start..end.min(40) {
                    xh[i][0] = xl[i - 2][0] * alpha[0] - xl[i - 2][1] * alpha[1] + xl[i - 1][0] * alpha[2] - xl[i - 1][1] * alpha[3] + xl[i][0];
                    xh[i][1] = xl[i - 2][1] * alpha[0] + xl[i - 2][0] * alpha[1] + xl[i - 1][1] * alpha[2] + xl[i - 1][0] * alpha[3] + xl[i][1];
                }
                k += 1;
            }
        }
        let top = (self.m[1] + self.kx[1]) as usize;
        while k < top.min(64) { self.x_high[k] = [[0.0; 2]; 40]; k += 1; }
        Ok(())
    }

    fn mapping(&mut self, ch: usize) -> Result<(), ()> {
        let kx = self.kx[1];
        let d = &mut self.data[ch];
        d.s_indexmapped[1..].iter_mut().for_each(|r| r.fill(0));
        for e in 0..d.num_env {
            let fr = d.freq_res[e + 1] as usize;
            let ilim = self.n[fr];
            let table: &[i32] = if fr != 0 { &self.f_tablehigh } else { &self.f_tablelow };
            if kx != table[0] { return Err(()); }
            for i in 0..ilim {
                for m in table[i]..table[i + 1] { self.e_origmapped[e][(m - kx) as usize] = d.env_facs[e + 1][i]; }
            }
            let k = (d.num_noise > 1 && d.t_env[e] >= d.t_q[1]) as usize;
            for i in 0..self.n_q {
                for m in self.f_tablenoise[i]..self.f_tablenoise[i + 1] { self.q_mapped[e][(m - kx) as usize] = d.noise_facs[k + 1][i]; }
            }
            for i in 0..self.n[1] {
                if d.add_harmonic_flag {
                    let mid = ((self.f_tablehigh[i] + self.f_tablehigh[i + 1]) >> 1) - kx;
                    let mid = mid as usize;
                    d.s_indexmapped[e + 1][mid] = (d.add_harmonic[i] && (e as i32 >= d.e_a[1] || d.s_indexmapped[0][mid] == 1)) as u8;
                }
            }
            for i in 0..ilim {
                let (lo, hi) = ((table[i] - kx) as usize, (table[i + 1] - kx) as usize);
                let present = d.s_indexmapped[e + 1][lo..hi].iter().any(|&s| s != 0) as u8;
                self.s_mapped[e][lo..hi].fill(present);
            }
        }
        d.s_indexmapped[0] = d.s_indexmapped[d.num_env];
        Ok(())
    }

    fn env_estimate(&mut self, ch: usize) {
        let kx1 = self.kx[1] as usize;
        let d = &self.data[ch];
        let sum_square = |x: &[[f32; 2]]| -> f32 {
            let (mut s0, mut s1) = (0f32, 0f32);
            let mut i = 0;
            while i < x.len() {
                s0 += x[i][0] * x[i][0];
                s1 += x[i][1] * x[i][1];
                s0 += x[i + 1][0] * x[i + 1][0];
                s1 += x[i + 1][1] * x[i + 1][1];
                i += 2;
            }
            s0 + s1
        };
        if self.interpol_freq {
            for e in 0..d.num_env {
                let recip = 0.5f32 / (d.t_env[e + 1] - d.t_env[e]) as f32;
                let ilb = d.t_env[e] as usize * 2 + ENV_ADJ;
                let iub = d.t_env[e + 1] as usize * 2 + ENV_ADJ;
                if ilb >= 40 { return; }
                for m in 0..self.m[1] as usize {
                    self.e_curr[e][m] = sum_square(&self.x_high[m + kx1][ilb..iub.min(40)]) * recip;
                }
            }
        } else {
            for e in 0..d.num_env {
                let env_size = 2 * (d.t_env[e + 1] - d.t_env[e]);
                let ilb = d.t_env[e] as usize * 2 + ENV_ADJ;
                let iub = d.t_env[e + 1] as usize * 2 + ENV_ADJ;
                if ilb >= 40 { return; }
                let fr = d.freq_res[e + 1] as usize;
                let table: &[i32] = if fr != 0 { &self.f_tablehigh } else { &self.f_tablelow };
                for p in 0..self.n[fr] {
                    let den = env_size * (table[p + 1] - table[p]);
                    let mut sum = 0f32;
                    for k in table[p]..table[p + 1] { sum += sum_square(&self.x_high[k as usize][ilb..iub.min(40)]); }
                    sum /= den as f32;
                    for k in table[p]..table[p + 1] { self.e_curr[e][k as usize - kx1] = sum; }
                }
            }
        }
    }

    fn gain_calc(&mut self, ch: usize) {
        const LIMGAIN: [f32; 4] = [0.70795, 1.0, 1.41254, 10000000000.0];
        let d = &self.data[ch];
        let kx = self.kx[1];
        for e in 0..d.num_env {
            let delta = !(e as i32 == d.e_a[1] || e as i32 == d.e_a[0]);
            for k in 0..self.n_lim {
                let (lo, hi) = ((self.f_tablelim[k] - kx) as usize, (self.f_tablelim[k + 1] - kx) as usize);
                for m in lo..hi {
                    let temp = self.e_origmapped[e][m] / (1.0 + self.q_mapped[e][m]);
                    self.q_m[e][m] = (temp * self.q_mapped[e][m]).sqrt();
                    self.s_m[e][m] = (temp * d.s_indexmapped[e + 1][m] as f32).sqrt();
                    self.gain[e][m] = if self.s_mapped[e][m] == 0 {
                        (self.e_origmapped[e][m] / ((1.0 + self.e_curr[e][m]) * (1.0 + self.q_mapped[e][m] * delta as u8 as f32))).sqrt()
                    } else {
                        (self.e_origmapped[e][m] * self.q_mapped[e][m] / ((1.0 + self.e_curr[e][m]) * (1.0 + self.q_mapped[e][m]))).sqrt()
                    };
                    self.gain[e][m] += f32::MIN_POSITIVE;
                }
                let (mut s0, mut s1) = (0f32, 0f32);
                for m in lo..hi { s0 += self.e_origmapped[e][m]; s1 += self.e_curr[e][m]; }
                let gain_max = (LIMGAIN[self.limiter_gains as usize] * ((f32::EPSILON + s0) / (f32::EPSILON + s1)).sqrt()).min(100000.0);
                for m in lo..hi {
                    let q_m_max = self.q_m[e][m] * gain_max / self.gain[e][m];
                    self.q_m[e][m] = self.q_m[e][m].min(q_m_max);
                    self.gain[e][m] = self.gain[e][m].min(gain_max);
                }
                let (mut s0, mut s1) = (0f32, 0f32);
                for m in lo..hi {
                    s0 += self.e_origmapped[e][m];
                    s1 += self.e_curr[e][m] * self.gain[e][m] * self.gain[e][m] + self.s_m[e][m] * self.s_m[e][m]
                        + if delta && self.s_m[e][m] == 0.0 { self.q_m[e][m] * self.q_m[e][m] } else { 0.0 };
                }
                let gain_boost = ((f32::EPSILON + s0) / (f32::EPSILON + s1)).sqrt().min(1.584893192);
                for m in lo..hi {
                    self.gain[e][m] *= gain_boost;
                    self.q_m[e][m] *= gain_boost;
                    self.s_m[e][m] *= gain_boost;
                }
            }
        }
    }

    fn hf_assemble(&mut self, ch: usize, frame: u64) {
        const H_SMOOTH: [f32; 5] = [0.33333333333333, 0.30150283239582, 0.21816949906249, 0.11516383427084, 0.03183050093751];
        let h_sl = if self.smoothing_mode { 0 } else { 4 };
        let kx = self.kx[1] as usize;
        let m_max = self.m[1] as usize;
        let reset = self.reset;
        let slots = self.slots as u64;
        let d = &mut self.data[ch];
        if self.fresh_phase[ch] {
            // where a continuous decode from the stream's start would have the noise and sine phases now
            let slot = 2 * (slots * frame) as i64 + 2 * d.t_env[0] as i64;
            d.f_indexnoise = ((slot * m_max as i64).rem_euclid(512)) as usize;
            d.f_indexsine = (slot.rem_euclid(4)) as usize;
            self.fresh_phase[ch] = false;
        }
        let ypos = d.ypos;
        let mut indexnoise = d.f_indexnoise;
        let mut indexsine = d.f_indexsine;
        let t0 = 2 * d.t_env[0] as usize;
        if reset {
            for i in 0..h_sl {
                d.g_temp[i + t0][..m_max].copy_from_slice(&self.gain[0][..m_max]);
                d.q_temp[i + t0][..m_max].copy_from_slice(&self.q_m[0][..m_max]);
            }
        } else if h_sl > 0 {
            let old = 2 * d.t_env_num_env_old as usize;
            for i in 0..4 {
                d.g_temp[i + t0] = d.g_temp[i + old];
                d.q_temp[i + t0] = d.q_temp[i + old];
            }
        }
        for e in 0..d.num_env {
            for i in 2 * d.t_env[e] as usize..2 * d.t_env[e + 1] as usize {
                d.g_temp[h_sl + i][..m_max].copy_from_slice(&self.gain[e][..m_max]);
                d.q_temp[h_sl + i][..m_max].copy_from_slice(&self.q_m[e][..m_max]);
            }
        }
        for e in 0..d.num_env {
            let smooth = !(e as i32 == d.e_a[0] || e as i32 == d.e_a[1]);
            for i in 2 * d.t_env[e] as usize..2 * d.t_env[e + 1] as usize {
                let mut g_filt = [0f32; 48];
                let mut q_filt = [0f32; 48];
                if h_sl > 0 && smooth {
                    for m in 0..m_max {
                        let idx1 = i + h_sl;
                        for j in 0..=h_sl {
                            g_filt[m] += d.g_temp[idx1 - j][m] * H_SMOOTH[j];
                            q_filt[m] += d.q_temp[idx1 - j][m] * H_SMOOTH[j];
                        }
                    }
                } else {
                    g_filt[..m_max].copy_from_slice(&d.g_temp[i + h_sl][..m_max]);
                    q_filt[..m_max].copy_from_slice(&d.q_temp[i][..m_max]);
                }
                let y = &mut d.y[ypos][i];
                for m in 0..m_max {
                    let xh = self.x_high[kx + m][i + ENV_ADJ];
                    y[kx + m] = [xh[0] * g_filt[m], xh[1] * g_filt[m]];
                }
                if smooth {
                    let (phi0, phi1): (f32, f32) = match indexsine {
                        0 => (1.0, 0.0),
                        1 => (0.0, 1.0 - 2.0 * (kx & 1) as f32),
                        2 => (-1.0, 0.0),
                        _ => (0.0, -(1.0 - 2.0 * (kx & 1) as f32)),
                    };
                    let mut phi1 = phi1;
                    let mut noise = indexnoise;
                    for m in 0..m_max {
                        noise = (noise + 1) & 0x1ff;
                        let s = self.s_m[e][m];
                        let yy = &mut y[kx + m];
                        if s != 0.0 {
                            yy[0] += s * phi0;
                            yy[1] += s * phi1;
                        } else {
                            yy[0] += q_filt[m] * t::SBR_NOISE[2 * noise];
                            yy[1] += q_filt[m] * t::SBR_NOISE[2 * noise + 1];
                        }
                        phi1 = -phi1;
                    }
                } else {
                    let idx = indexsine & 1;
                    let a: i32 = 1 - (((indexsine + (kx & 1)) & 2) as i32);
                    let bb: i32 = (a ^ -(idx as i32)) + idx as i32;
                    let mut m = 0;
                    while m + 1 < m_max {
                        y[kx + m][idx] += self.s_m[e][m] * a as f32;
                        y[kx + m + 1][idx] += self.s_m[e][m + 1] * bb as f32;
                        m += 2;
                    }
                    if m_max & 1 == 1 { y[kx + m][idx] += self.s_m[e][m] * a as f32; }
                }
                indexnoise = (indexnoise + m_max) & 0x1ff;
                indexsine = (indexsine + 1) & 3;
            }
        }
        d.f_indexnoise = indexnoise;
        d.f_indexsine = indexsine;
    }

    fn x_gen(&mut self, ch: usize) {
        let i_f = self.slots * 2;
        let d = &self.data[ch];
        let i_temp = (2 * d.t_env_num_env_old - i_f as i32).max(0) as usize;
        let y0 = &d.y[1 - d.ypos];
        let y1 = &d.y[d.ypos];
        let x = &mut self.x[ch];
        for part in x.iter_mut() { for row in part.iter_mut() { row.fill(0.0); } }
        let (kx0, m0, kx1, m1) = (self.kx[0] as usize, self.m[0] as usize, self.kx[1] as usize, self.m[1] as usize);
        for k in 0..kx0.min(32) {
            for i in 0..i_temp { x[0][i][k] = self.x_low[k][i + ENV_ADJ][0]; x[1][i][k] = self.x_low[k][i + ENV_ADJ][1]; }
        }
        for k in kx0..(kx0 + m0).min(64) {
            for i in 0..i_temp { x[0][i][k] = y0[i + i_f][k][0]; x[1][i][k] = y0[i + i_f][k][1]; }
        }
        for k in 0..kx1.min(32) {
            for i in i_temp..38 { x[0][i][k] = self.x_low[k][i + ENV_ADJ][0]; x[1][i][k] = self.x_low[k][i + ENV_ADJ][1]; }
        }
        for k in kx1..(kx1 + m1).min(64) {
            for i in i_temp..i_f { x[0][i][k] = y1[i][k][0]; x[1][i][k] = y1[i][k][1]; }
        }
    }

    /// The HF reconstruction of one element's frame: `l` (and `r`) hold the core's frame in their first half and
    /// get the SBR output (twice as long). For mono with parametric stereo, `r` gets the right channel.
    pub fn apply(&mut self, l: &mut [f32], r: &mut [f32], frame: u64) {
        let nch = self.nch;
        let id = self.id;
        if !self.kx_and_m_pushed {
            self.kx[0] = self.kx[1];
            self.m[0] = self.m[1];
        } else {
            self.kx_and_m_pushed = false;
        }
        if self.start && !self.ready_for_dequant { self.turnoff(); }
        if self.start {
            self.dequant(id);
            self.ready_for_dequant = false;
        }
        let (inp, outn) = (self.slots * 64, if self.downsampled { self.slots * 64 } else { self.slots * 128 });
        for ch in 0..nch {
            let input: Vec<f32> = if ch == 0 { l[..inp].to_vec() } else { r[..inp].to_vec() };
            self.analysis(ch, &input);
            self.lf_gen(ch);
            self.data[ch].ypos ^= 1;
            if self.start {
                self.inverse_filter();
                self.chirp(ch);
                let mut ok = self.data[ch].num_env > 0 && self.hf_gen(ch).is_ok();
                if ok { ok = self.mapping(ch).is_ok(); }
                if ok {
                    self.env_estimate(ch);
                    self.gain_calc(ch);
                    self.hf_assemble(ch, frame);
                } else {
                    self.turnoff();
                }
            }
            self.x_gen(ch);
        }
        let mut out_ch = nch;
        if let Some(ps) = self.ps.as_mut() {
            let [x0, x1] = &mut *self.x;
            if ps.start {
                ps.apply(x0, x1, (self.kx[1] + self.m[1]) as usize);
            } else {
                *x1 = *x0;
            }
            out_ch = 2;
        }
        self.synthesis(0, &mut l[..outn]);
        if out_ch == 2 { self.synthesis(1, &mut r[..outn]); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The fast analysis and synthesis banks against the formulas of 14496-3 4.6.18.4.
    #[test]
    fn qmf_matches_definition() {
        let mut s = Sbr::new(44100, false, false, false, false);
        let mut x = 0x1234_5678u32;
        let mut rnd = || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; (x as f32 / u32::MAX as f32 - 0.5) * 1000.0 };
        let input: Vec<f32> = (0..1024).map(|_| rnd()).collect();
        s.analysis(0, &input);
        // the direct analysis of the last slot
        let mut hist = vec![0f32; 320 + 1024];
        hist[320..].copy_from_slice(&input);
        let xs = &hist[hist.len() - 320..];
        let mut u = [0f64; 64];
        for n in 0..64 { for j in 0..5 { let i = n + 64 * j; u[n] += xs[319 - i] as f64 * t::QMF_WINDOW_DS[i] as f64; } }
        let buf = s.data[0].ypos;
        for k in 0..32 {
            let (mut re, mut im) = (0f64, 0f64);
            for n in 0..64 { let a = PI / 64.0 * (k as f64 + 0.5) * (2.0 * n as f64 - 0.5); re += 2.0 * u[n] * a.cos(); im += 2.0 * u[n] * a.sin(); }
            let w = s.data[0].w[buf][31][k];
            assert!((w[0] as f64 - re).abs() < 0.05 && (w[1] as f64 - im).abs() < 0.05, "k={k} {w:?} {re} {im}");
        }
        // synthesis: one slot of random X into a cleared bank, v against the formula
        for l in 0..38 { for k in 0..64 { s.x[0][0][l][k] = rnd(); s.x[0][1][l][k] = rnd(); } }
        s.data[0].syn.fill(0.0);
        let mut out = vec![0f32; 2048];
        s.synthesis(0, &mut out);
        // after 32 slots, syn[0..128] holds the last slot's v
        for n in 0..128 {
            let mut v = 0f64;
            for k in 0..64 { let a = PI / 128.0 * (k as f64 + 0.5) * (2.0 * n as f64 - 255.0); v += (s.x[0][0][31][k] as f64 * a.cos() - s.x[0][1][31][k] as f64 * a.sin()) / 64.0; }
            assert!((s.data[0].syn[n] as f64 - v).abs() < 1e-3, "n={n} {} {v}", s.data[0].syn[n]);
        }
    }
}
