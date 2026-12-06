//! The AudioSpecificConfig (ISO 14496-3 1.6.2.1) with its GASpecificConfig and program_config_element, and the
//! channel layout they describe: which element carries which speaker, in WAV (WAVEFORMATEXTENSIBLE) order.
use super::bits::Bits;

pub const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// The table index for a rate that isn't one of the standard ones (the nearest band, as 14496-3 4.5.1.1 says).
pub fn rate_index(rate: u32) -> usize {
    const T: [u32; 11] = [92017, 75132, 55426, 46009, 37566, 27713, 23004, 18783, 13856, 11502, 9391];
    T.iter().position(|&t| rate >= t).unwrap_or(11)
}

pub const SCE: u8 = 0;
pub const CPE: u8 = 1;
pub const CCE: u8 = 2;
pub const LFE: u8 = 3;

#[derive(Clone, Debug, Default)]
pub struct Pce {
    pub front: Vec<(bool, u8)>,
    pub side: Vec<(bool, u8)>,
    pub back: Vec<(bool, u8)>,
    pub lfe: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Asc {
    /// The core's object type: 1 Main, 2 LC, 3 SSR, 4 LTP.
    pub aot: u8,
    pub sf_index: usize,
    pub rate: u32,
    pub chan_config: u8,
    /// 960-sample frames
    pub short_frame: bool,
    /// SBR: 1 signalled, 0 signalled absent, −1 unknown (implicit signalling possible)
    pub sbr: i8,
    /// Parametric stereo, the same way
    pub ps: i8,
    /// The SBR output rate when signalled
    pub ext_rate: u32,
    pub pce: Option<Pce>,
}

fn aot(b: &mut Bits) -> u8 {
    let a = b.get(5) as u8;
    if a == 31 { 32 + b.get(6) as u8 } else { a }
}

fn rate(b: &mut Bits) -> (usize, u32) {
    let i = b.get(4) as usize;
    if i == 15 { let r = b.get(24); (rate_index(r), r) } else if i < 13 { (i, RATES[i]) } else { (i, 0) }
}

/// A program_config_element after its element_instance_tag. `align_ref` is the bit position byte alignment is
/// relative to.
pub fn read_pce(b: &mut Bits, align_ref: usize) -> Option<Pce> {
    b.skip(2); // object type
    b.skip(4); // sampling frequency index
    let (nf, ns, nb, nl, na, nc) = (b.get(4), b.get(4), b.get(4), b.get(2), b.get(3), b.get(4));
    if b.bit() { b.skip(4); }
    if b.bit() { b.skip(4); }
    if b.bit() { b.skip(3); }
    let mut p = Pce::default();
    let els = |b: &mut Bits, n: u32| (0..n).map(|_| (b.bit(), b.get(4) as u8)).collect::<Vec<_>>();
    p.front = els(b, nf);
    p.side = els(b, ns);
    p.back = els(b, nb);
    p.lfe = (0..nl).map(|_| b.get(4) as u8).collect();
    b.skip(4 * na as usize);
    b.skip(5 * nc as usize);
    let rel = (b.pos() - align_ref) % 8;
    if rel != 0 { b.skip(8 - rel); }
    let comment = b.get(8) as usize;
    b.skip(comment * 8);
    if b.over() { None } else { Some(p) }
}

pub fn parse_asc(d: &[u8]) -> Result<Asc, String> {
    let mut b = Bits::new(d);
    let mut a = aot(&mut b);
    let (sf_index, rate_v) = rate(&mut b);
    let chan_config = b.get(4) as u8;
    let (mut sbr, mut ps, mut ext_rate) = (-1i8, -1i8, 0u32);
    if a == 5 || a == 29 {
        sbr = 1;
        if a == 29 { ps = 1; }
        ext_rate = rate(&mut b).1;
        a = aot(&mut b);
        if a == 22 { b.skip(4); } // ER BSAC extension channel configuration
    }
    if !matches!(a, 1..=4) { return Err(format!("unsupported AAC object type {a}")); }
    if rate_v == 0 { return Err("bad AAC sample rate".into()); }
    // GASpecificConfig
    let short_frame = b.bit();
    if b.bit() { b.skip(14); } // dependsOnCoreCoder: coreCoderDelay
    let ext_flag = b.bit();
    let mut pce = None;
    if chan_config == 0 { b.skip(4); pce = read_pce(&mut b, 0); if pce.is_none() { return Err("bad AAC program config".into()); } }
    if ext_flag { b.skip(1); } // extensionFlag3 (object types 1–4 have no other fields)
    // backward-compatible explicit SBR / PS signalling after the config
    if sbr == -1 && b.left() >= 16 && b.peek(11) == 0x2b7 {
        b.skip(11);
        if aot(&mut b) == 5 {
            sbr = b.get(1) as i8;
            if sbr == 1 {
                ext_rate = rate(&mut b).1;
                if b.left() >= 12 && b.peek(11) == 0x548 { b.skip(11); ps = b.get(1) as i8; }
            }
        }
    }
    Ok(Asc { aot: a, sf_index, rate: rate_v, chan_config, short_frame, sbr, ps, ext_rate, pce })
}

// speaker positions, by their WAVEFORMATEXTENSIBLE bit
pub const FL: u32 = 0;
pub const FR: u32 = 1;
pub const FC: u32 = 2;
pub const LF: u32 = 3;
pub const BL: u32 = 4;
pub const BR: u32 = 5;
pub const FLC: u32 = 6;
pub const FRC: u32 = 7;
pub const BC: u32 = 8;
pub const SL: u32 = 9;
pub const SR: u32 = 10;
pub const TFL: u32 = 12;
pub const TFR: u32 = 14;

/// One element of the layout: its type and instance tag, and the speaker position of each of its channels.
#[derive(Clone, Debug)]
pub struct Slot { pub kind: u8, pub id: u8, pub pos: [u32; 2] }

/// The layout of a channel configuration (1–7, 11, 12, 14).
pub fn config_layout(cfg: u8) -> Option<Vec<Slot>> {
    let s = |kind, id, a, b| Slot { kind, id, pos: [a, b] };
    Some(match cfg {
        1 => vec![s(SCE, 0, FC, 0)],
        2 => vec![s(CPE, 0, FL, FR)],
        3 => vec![s(SCE, 0, FC, 0), s(CPE, 0, FL, FR)],
        4 => vec![s(SCE, 0, FC, 0), s(CPE, 0, FL, FR), s(SCE, 1, BC, 0)],
        5 => vec![s(SCE, 0, FC, 0), s(CPE, 0, FL, FR), s(CPE, 1, BL, BR)],
        6 => vec![s(SCE, 0, FC, 0), s(CPE, 0, FL, FR), s(CPE, 1, BL, BR), s(LFE, 0, LF, 0)],
        // 7: 14496-3 names the second pair left/right outside front, but encoders (FFmpeg, FDK) use it for 7.1
        // with side surrounds, and decoders follow
        7 => vec![s(SCE, 0, FC, 0), s(CPE, 0, FL, FR), s(CPE, 1, SL, SR), s(CPE, 2, BL, BR), s(LFE, 0, LF, 0)],
        11 => vec![s(SCE, 0, FC, 0), s(CPE, 0, FL, FR), s(CPE, 1, BL, BR), s(SCE, 1, BC, 0), s(LFE, 0, LF, 0)],
        12 => vec![s(SCE, 0, FC, 0), s(CPE, 0, FL, FR), s(CPE, 1, SL, SR), s(CPE, 2, BL, BR), s(LFE, 0, LF, 0)],
        14 => vec![s(SCE, 0, FC, 0), s(CPE, 0, FL, FR), s(CPE, 1, BL, BR), s(LFE, 0, LF, 0), s(CPE, 2, TFL, TFR)],
        _ => return None,
    })
}

/// The layout a program_config_element describes (positions past the standard ones get 100+).
pub fn pce_layout(p: &Pce) -> Vec<Slot> {
    let mut v = Vec::new();
    let mut extra = 100u32;
    let mut next = || { extra += 1; extra };
    let el = |cpe: bool| if cpe { CPE } else { SCE };
    // front: a leading SCE is the centre; the last pair is left/right, an earlier one left/right of centre
    let pairs = p.front.iter().filter(|e| e.0).count();
    let mut seen_pairs = 0;
    for (i, &(cpe, id)) in p.front.iter().enumerate() {
        if cpe {
            seen_pairs += 1;
            let pos = if seen_pairs == pairs { [FL, FR] } else if seen_pairs == pairs - 1 { [FLC, FRC] } else { [next(), next()] };
            v.push(Slot { kind: CPE, id, pos });
        } else {
            let pos = if i == 0 { FC } else { next() };
            v.push(Slot { kind: SCE, id, pos: [pos, 0] });
        }
    }
    let mut side_pair = false;
    for &(cpe, id) in &p.side {
        let pos = if cpe && !side_pair { side_pair = true; [SL, SR] } else if cpe { [next(), next()] } else { [next(), 0] };
        v.push(Slot { kind: el(cpe), id, pos });
    }
    let back_pairs = p.back.iter().filter(|e| e.0).count();
    let mut seen = 0;
    let mut bc = false;
    for &(cpe, id) in &p.back {
        let pos = if cpe {
            seen += 1;
            if !side_pair && back_pairs >= 2 && seen == 1 { side_pair = true; [SL, SR] }
            else if seen == back_pairs { [BL, BR] } else { [next(), next()] }
        } else if !bc { bc = true; [BC, 0] } else { [next(), 0] };
        v.push(Slot { kind: el(cpe), id, pos });
    }
    for (i, &id) in p.lfe.iter().enumerate() { v.push(Slot { kind: LFE, id, pos: [if i == 0 { LF } else { next() }, 0] }); }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn asc_variants() {
        // LC 44.1 kHz stereo
        let a = parse_asc(&[0x12, 0x10]).unwrap();
        assert_eq!((a.aot, a.rate, a.chan_config, a.sbr), (2, 44100, 2, -1));
        // HE-AAC explicit (object type 5), 22.05 kHz core → 44.1 kHz, stereo
        let a = parse_asc(&[0x2B, 0x92, 0x08, 0x00]).unwrap();
        assert_eq!((a.aot, a.rate, a.sbr, a.ext_rate), (2, 22050, 1, 44100));
        // LC with backward-compatible SBR+PS signalling: 0x2b7, aot 5, sbr 1, ext idx 4 (44.1k), 0x548, ps 1
        let a = parse_asc(&[0x13, 0x88, 0x56, 0xE5, 0xA5, 0x48, 0x80]).unwrap();
        assert_eq!((a.aot, a.rate, a.chan_config, a.sbr, a.ps, a.ext_rate), (2, 22050, 1, 1, 1, 44100));
    }
}
