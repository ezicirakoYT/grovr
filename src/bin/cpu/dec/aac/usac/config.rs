//! The USAC configuration (ISO/IEC 23003-3 5.2, Tables 5–16): UsacConfig with its channel configuration, the
//! decoder configuration (one entry per element: core coder, SBR, MPEG Surround 2-1-2, extension elements) and
//! the configuration extensions (skipped by their length). Also the AudioSpecificConfig wrapper (object type 42).
use super::super::bits::Bits;
use super::super::config as aac_config;

/// escapedValue(nBits1, nBits2, nBits3) (Table 16).
pub fn escaped(b: &mut Bits, n1: u32, n2: u32, n3: u32) -> u32 {
    let mut v = b.get(n1);
    if v == (1 << n1) - 1 {
        let v2 = b.get(n2);
        v += v2;
        if n3 > 0 && v2 == (1 << n2) - 1 { v += b.get(n3); }
    }
    v
}

/// The usacSamplingFrequencyIndex table (Table 7); 0 for reserved entries.
const RATES: [u32; 31] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350, 0, 0, 57600,
    51200, 40000, 38400, 34150, 28800, 25600, 20000, 19200, 17075, 14400, 12800, 9600, 0, 0, 0,
];

pub const SCE: u8 = 0;
pub const CPE: u8 = 1;
pub const LFE: u8 = 2;
pub const EXT: u8 = 3;

#[allow(dead_code)]
pub const EXT_FILL: u32 = 0;
#[allow(dead_code)]
pub const EXT_MPEGS: u32 = 1;
#[allow(dead_code)]
pub const EXT_SAOC: u32 = 2;
#[allow(dead_code)]
pub const EXT_AUDIOPREROLL: u32 = 3;
#[allow(dead_code)]
pub const EXT_UNI_DRC: u32 = 4;

/// SbrDfltHeader (Table 13): the header values a frame can refer to instead of sending its own.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SbrHeader {
    pub start_freq: u8,
    pub stop_freq: u8,
    pub freq_scale: u8,
    pub alter_scale: u8,
    pub noise_bands: u8,
    pub limiter_bands: u8,
    pub limiter_gains: u8,
    pub interpol_freq: bool,
    pub smoothing_mode: bool,
}

/// SbrConfig (Table 12).
#[derive(Clone, Copy, Debug, Default)]
pub struct SbrConfig {
    pub harmonic: bool,
    pub inter_tes: bool,
    pub pvc: bool,
    pub dflt: SbrHeader,
}

/// Mps212Config (Table 14).
#[derive(Clone, Copy, Debug, Default)]
pub struct MpsConfig {
    pub freq_res: u8,
    pub fixed_gain: u8,
    pub temp_shape: u8,
    pub decorr: u8,
    pub high_rate: bool,
    pub phase_coding: bool,
    pub ott_bands_phase: u8,
    pub residual_bands: u8,
    pub pseudo_lr: bool,
    pub env_quant_mode: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Elem {
    pub kind: u8,
    pub tw_mdct: bool,
    pub noise_filling: bool,
    pub sbr: Option<SbrConfig>,
    /// 0: plain stereo; 1: MPS 2-1-2 from a mono core; 2: MPS with a residual; 3: MPS on a stereo core
    pub stereo_config: u8,
    pub mps: Option<MpsConfig>,
    pub ext_type: u32,
    pub ext_default_len: u32,
    pub ext_frag: bool,
    pub ext_config: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// the output rate (with SBR, the core runs at a fraction of it)
    pub rate: u32,
    #[allow(dead_code)]
    pub core_rate: u32,
    /// the core's scalefactor band table index
    pub sf_index: usize,
    /// coreCoderFrameLength: 768 or 1024
    pub ccfl: usize,
    /// coreSbrFrameLengthIndex: 0, 1 none; 2 8:3; 3 2:1; 4 4:1
    pub sbr_index: u8,
    pub chan_config: u8,
    /// bsOutputChannelPos of each output channel (channelConfigurationIndex 0)
    pub out_pos: Vec<u8>,
    pub elems: Vec<Elem>,
}

impl Config {
    /// Output samples per frame and channel.
    pub fn frame_len(&self) -> usize {
        match self.sbr_index { 2 => 2048, 3 => 2048, 4 => 4096, _ => self.ccfl }
    }
    pub fn sbr(&self) -> bool { self.sbr_index >= 2 }
}

fn sbr_config(b: &mut Bits) -> SbrConfig {
    let harmonic = b.bit();
    let inter_tes = b.bit();
    let pvc = b.bit();
    let start_freq = b.get(4) as u8;
    let stop_freq = b.get(4) as u8;
    let extra1 = b.bit();
    let extra2 = b.bit();
    let mut h = SbrHeader { start_freq, stop_freq, freq_scale: 2, alter_scale: 1, noise_bands: 2, limiter_bands: 2, limiter_gains: 2, interpol_freq: true, smoothing_mode: true };
    if extra1 {
        h.freq_scale = b.get(2) as u8;
        h.alter_scale = b.get(1) as u8;
        h.noise_bands = b.get(2) as u8;
    }
    if extra2 {
        h.limiter_bands = b.get(2) as u8;
        h.limiter_gains = b.get(2) as u8;
        h.interpol_freq = b.bit();
        h.smoothing_mode = b.bit();
    }
    SbrConfig { harmonic, inter_tes, pvc, dflt: h }
}

fn mps_config(b: &mut Bits, sci: u8) -> Result<MpsConfig, String> {
    const BANDS: [u8; 8] = [0, 28, 20, 14, 10, 7, 5, 4];
    const PHASE: [u8; 8] = [0, 10, 10, 7, 5, 3, 2, 2];
    let mut m = MpsConfig::default();
    m.freq_res = b.get(3) as u8;
    if m.freq_res == 0 { return Err("reserved MPS frequency resolution".into()); }
    let bands = BANDS[m.freq_res as usize];
    m.fixed_gain = b.get(3) as u8;
    m.temp_shape = b.get(2) as u8;
    m.decorr = b.get(2) as u8;
    m.high_rate = b.bit();
    m.phase_coding = b.bit();
    m.ott_bands_phase = PHASE[m.freq_res as usize];
    if b.bit() { m.ott_bands_phase = b.get(5) as u8; }
    if m.ott_bands_phase > bands { return Err("bad MPS phase bands".into()); }
    if sci > 1 {
        m.residual_bands = b.get(5) as u8;
        if m.residual_bands > bands { return Err("bad MPS residual bands".into()); }
        m.ott_bands_phase = m.ott_bands_phase.max(m.residual_bands);
        m.pseudo_lr = b.bit();
    }
    if m.temp_shape == 2 { m.env_quant_mode = b.bit(); }
    Ok(m)
}

/// UsacConfig() from its first bit.
pub fn parse(b: &mut Bits) -> Result<Config, String> {
    let fi = b.get(5) as usize;
    let rate = if fi == 0x1f { b.get(24) } else { RATES.get(fi).copied().unwrap_or(0) };
    if rate == 0 || rate > 384000 { return Err("bad USAC sample rate".into()); }
    let sbr_index = b.get(3) as u8;
    if sbr_index > 4 { return Err("reserved coreSbrFrameLengthIndex".into()); }
    let ccfl = if matches!(sbr_index, 0 | 2) { 768 } else { 1024 };
    let core_rate = match sbr_index { 2 => rate * 3 / 8, 3 => rate / 2, 4 => rate / 4, _ => rate };
    let chan_config = b.get(5) as u8;
    let mut out_pos = Vec::new();
    if chan_config == 0 {
        let n = escaped(b, 5, 8, 16);
        if n == 0 || n > 64 { return Err("bad USAC channel count".into()); }
        for _ in 0..n { out_pos.push(b.get(5) as u8); }
    }
    let num = escaped(b, 4, 8, 16) as usize + 1;
    if num > 64 { return Err("too many USAC elements".into()); }
    let mut elems = Vec::with_capacity(num);
    for _ in 0..num {
        let mut e = Elem { kind: b.get(2) as u8, ..Default::default() };
        match e.kind {
            SCE | CPE => {
                e.tw_mdct = b.bit();
                e.noise_filling = b.bit();
                if sbr_index >= 2 { e.sbr = Some(sbr_config(b)); }
                if e.kind == CPE && sbr_index >= 2 {
                    e.stereo_config = b.get(2) as u8;
                    if e.stereo_config > 0 { e.mps = Some(mps_config(b, e.stereo_config)?); }
                }
            }
            LFE => {}
            _ => {
                e.ext_type = escaped(b, 4, 8, 16);
                let len = escaped(b, 4, 8, 16) as usize;
                if b.bit() { e.ext_default_len = escaped(b, 8, 16, 0) + 1; }
                e.ext_frag = b.bit();
                if b.left() < 8 * len as isize { return Err("truncated USAC extension config".into()); }
                e.ext_config = (0..len).map(|_| b.get(8) as u8).collect();
            }
        }
        if b.over() { return Err("truncated UsacConfig".into()); }
        elems.push(e);
    }
    // UsacConfigExtension (loudness info, stream id, fill): nothing the decoding needs
    let channels: usize = elems.iter().map(|e| match e.kind { SCE | LFE => 1, CPE => 2, _ => 0 }).sum();
    if channels == 0 { return Err("no USAC audio elements".into()); }
    Ok(Config { rate, core_rate, sf_index: aac_config::rate_index(core_rate), ccfl, sbr_index, chan_config, out_pos, elems })
}

/// The UsacConfig inside an AudioSpecificConfig of object type 42 (None: another object type).
pub fn from_asc(asc: &[u8]) -> Option<Result<Config, String>> {
    let mut b = Bits::new(asc);
    let mut aot = b.get(5);
    if aot == 31 { aot = 32 + b.get(6); }
    if aot != 42 { return None; }
    if b.get(4) == 15 { b.skip(24); }
    b.skip(4); // channelConfiguration (UsacConfig says it again)
    Some(parse(&mut b))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conformance_configs() {
        // Fd_1_c1_0x03: 48 kHz mono, 1024, no SBR, an SCE and a fill element
        let c = from_asc(&[0xf9, 0x46, 0x23, 0x21, 0x10, 0xc0, 0x00]).unwrap().unwrap();
        assert_eq!((c.rate, c.ccfl, c.sbr_index, c.chan_config, c.elems.len()), (48000, 1024, 1, 1, 2));
        assert_eq!((c.elems[0].kind, c.elems[1].kind), (SCE, EXT));
        // exhale: AudioPreRoll, a CPE with noise filling, a loudness config extension
        let c = from_asc(&[0xf9, 0x46, 0x43, 0x22, 0x1c, 0xc0, 0x58, 0x52, 0x00, 0x20, 0x00, 0xa0, 0x40, 0x46, 0xd0, 0xb8, 0x00]).unwrap().unwrap();
        assert_eq!((c.elems[0].kind, c.elems[0].ext_type, c.elems[1].kind, c.elems[1].noise_filling), (EXT, EXT_AUDIOPREROLL, CPE, true));
        // garbage never panics
        let mut x = 0x2545_F491u32;
        for len in 0..64 {
            let d: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            let _ = parse(&mut Bits::new(&d));
        }
    }
}
#[cfg(test)]
mod dump {
    #[test]
    fn dump_env() {
        let Ok(h) = std::env::var("USAC_ASC") else { return };
        let b: Vec<u8> = (0..h.len() / 2).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap()).collect();
        println!("{:#?}", super::from_asc(&b));
    }
}
