//! SoundFont 2 banks. RIFF "sfbk" holds "sdta" (the 16-bit sample pool "smpl") and "pdta": presets ("phdr",
//! zones "pbag", generators "pgen", modulators "pmod") pointing at instruments ("inst", "ibag", "igen", "imod")
//! whose zones point at samples ("shdr"). Each preset zone × instrument zone whose key and velocity ranges meet
//! becomes one flat region: instrument generators set values (over the instrument's global zone and the spec
//! defaults), preset generators add to them. The standard default modulators (velocity → attenuation, CC7/11 →
//! volume, CC10 → pan, CC1 → vibrato, pitch wheel → pitch) are applied by the synthesizer; a bank's own CC1
//! modulator (to an LFO's pitch) changes the mod wheel depth. Only the structure is read here; samples are read
//! when a song first plays them.
use super::bank::{self, chunks, Bank, Env, LoopMode, Region, Sample};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

fn u16le(d: &[u8], o: usize) -> u16 { d.get(o..o + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]])) }
fn u32le(d: &[u8], o: usize) -> u32 { d.get(o..o + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) }

fn read_at(f: &mut File, at: u64, n: usize) -> Option<Vec<u8>> {
    f.seek(SeekFrom::Start(at)).ok()?;
    let mut v = vec![0u8; n];
    f.read_exact(&mut v).ok()?;
    Some(v)
}

const G_INSTRUMENT: u16 = 41;
const G_KEYRANGE: u16 = 43;
const G_VELRANGE: u16 = 44;
const G_SAMPLE: u16 = 53;
const NGEN: usize = 61;

/// A zone's generators (None = not set) and its CC1 modulator, if any: (destination, amount).
#[derive(Clone)]
struct Zone { g: [Option<i16>; NGEN], cc1: Option<(u16, i16)> }
impl Zone {
    fn new() -> Zone { Zone { g: [None; NGEN], cc1: None } }
    fn range(&self, gen: u16) -> (u8, u8) {
        match self.g[gen as usize] { Some(v) => { let v = v as u16; ((v & 0xFF).min(127) as u8, (v >> 8).min(127) as u8) } None => (0, 127) }
    }
    /// Zone values over a global zone's.
    fn over(&self, global: &Zone) -> Zone {
        let mut z = global.clone();
        for i in 0..NGEN { if self.g[i].is_some() { z.g[i] = self.g[i]; } }
        if self.cc1.is_some() { z.cc1 = self.cc1; }
        z
    }
}

/// Reads the zones of a bag list: hdr records (stride, bag index at `bag_off`), bags, gens, mods.
fn zones(hdr: &[u8], stride: usize, bag_off: usize, bags: &[u8], gens: &[u8], mods: &[u8]) -> Vec<Vec<Zone>> {
    let n = hdr.len() / stride;
    let mut out = Vec::new();
    for i in 0..n.saturating_sub(1) {
        let (b0, b1) = (u16le(hdr, i * stride + bag_off) as usize, u16le(hdr, (i + 1) * stride + bag_off) as usize);
        let mut zs = Vec::new();
        for b in b0..b1.min(bags.len() / 4) {
            let (g0, g1) = (u16le(bags, b * 4) as usize, u16le(bags, b * 4 + 4) as usize);
            let (m0, m1) = (u16le(bags, b * 4 + 2) as usize, u16le(bags, b * 4 + 6) as usize);
            let mut z = Zone::new();
            for g in g0..g1.min(gens.len() / 4) {
                let op = u16le(gens, g * 4) as usize;
                if op < NGEN { z.g[op] = Some(u16le(gens, g * 4 + 2) as i16); }
            }
            for m in m0..m1.min(mods.len() / 10) {
                let (src, dst, amt, asrc) = (u16le(mods, m * 10), u16le(mods, m * 10 + 2), u16le(mods, m * 10 + 4) as i16, u16le(mods, m * 10 + 6));
                // CC1 (continuous controller flag + index 1), no amount source: the mod wheel depth
                if src & 0xFF == 0x81 && asrc == 0 && (dst == 5 || dst == 6) { z.cc1 = Some((dst, amt)); }
            }
            zs.push(z);
        }
        out.push(zs);
    }
    out
}

pub fn load(path: &Path) -> Result<Bank, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let h = read_at(&mut f, 0, 12).ok_or("SF2 too short")?;
    let end = (u32le(&h, 4) as u64 + 8).min(flen);
    let (mut smpl, mut pdta) = (None, None);
    let mut o = 12u64;
    while o + 12 <= end {
        let Some(c) = read_at(&mut f, o, 12) else { break };
        let sz = u32le(&c, 4) as u64;
        let body = o + 8;
        let blen = sz.min(end - body);
        if &c[0..4] == b"LIST" {
            match &c[8..12] {
                b"sdta" => {
                    let mut p = body + 4;
                    while p + 8 <= body + blen {
                        let Some(s) = read_at(&mut f, p, 8) else { break };
                        let ssz = u32le(&s, 4) as u64;
                        if &s[0..4] == b"smpl" { smpl = Some((p + 8, ssz.min(body + blen - (p + 8)))); }
                        p += 8 + ssz + (ssz & 1);
                    }
                }
                b"pdta" => pdta = read_at(&mut f, body + 4, blen.saturating_sub(4) as usize),
                _ => {}
            }
        }
        o = body + sz + (sz & 1);
    }
    let (s_at, s_len) = smpl.ok_or("SF2 has no samples")?;
    let pd = pdta.ok_or("SF2 has no preset data")?;
    let mut sub: HashMap<[u8; 4], &[u8]> = HashMap::new();
    for (id, o, len) in chunks(&pd, 0, pd.len()) { sub.entry(id).or_insert(&pd[o..o + len]); }
    let get = |k: &[u8; 4]| -> &[u8] { sub.get(k).copied().unwrap_or(&[]) };
    let (phdr, pbag, pmod, pgen) = (get(b"phdr"), get(b"pbag"), get(b"pmod"), get(b"pgen"));
    let (inst, ibag, imod, igen, shdr) = (get(b"inst"), get(b"ibag"), get(b"imod"), get(b"igen"), get(b"shdr"));
    if phdr.len() < 76 || shdr.len() < 46 { return Err("SF2 preset data is empty".into()); }
    // samples (the terminal "EOS" record excluded); ROM samples are skipped
    let total = (s_len / 2) as u32;
    let mut samples = Vec::new();
    let mut shdrs = Vec::new(); // (sample index, start, end, loop start, loop end, rate, root, correction, type)
    for i in 0..shdr.len() / 46 - 1 {
        let r = &shdr[i * 46..i * 46 + 46];
        let (st, en, ls, le) = (u32le(r, 20), u32le(r, 24), u32le(r, 28), u32le(r, 32));
        let (rate, root, corr, ty) = (u32le(r, 36), r[40], r[41] as i8, u16le(r, 44));
        let en = en.min(total);
        if ty & 0x8000 != 0 || st >= en || rate == 0 { shdrs.push(None); continue; }
        samples.push(Sample::new(s_at + st as u64 * 2, en - st, 16, 2));
        shdrs.push(Some(((samples.len() - 1) as u32, st, en, ls, le, rate, root, corr)));
    }
    let izones = zones(inst, 22, 20, ibag, igen, imod);
    let pzones = zones(phdr, 38, 24, pbag, pgen, pmod);
    let mut presets = HashMap::new();
    let mut names = HashMap::new();
    for (pi, pz) in pzones.iter().enumerate() {
        let rec = &phdr[pi * 38..pi * 38 + 38];
        let (prog, bnk) = (u16le(rec, 20), u16le(rec, 22));
        if prog > 127 || bnk > 128 { continue; }
        let (drum, bankv) = if bnk == 128 { (true, 0u8) } else { (false, bnk as u8) };
        let pglobal = match pz.first() { Some(z) if z.g[G_INSTRUMENT as usize].is_none() => z.clone(), _ => Zone::new() };
        let mut regions = Vec::new();
        for z in pz.iter() {
            let Some(ii) = z.g[G_INSTRUMENT as usize] else { continue };
            let pzz = z.over(&pglobal);
            let Some(iz) = izones.get(ii as u16 as usize) else { continue };
            let iglobal = match iz.first() { Some(z) if z.g[G_SAMPLE as usize].is_none() => z.clone(), _ => Zone::new() };
            for z2 in iz.iter() {
                let Some(si) = z2.g[G_SAMPLE as usize] else { continue };
                let izz = z2.over(&iglobal);
                let Some(Some(sh)) = shdrs.get(si as u16 as usize) else { continue };
                if let Some(r) = region(&pzz, &izz, *sh) { regions.push(r); }
            }
        }
        if regions.is_empty() { continue; }
        let k = bank::key(drum, bankv, prog as u8);
        names.entry(k).or_insert_with(|| super::smf::text(&rec[0..20]));
        presets.entry(k).or_insert_with(|| Arc::new(regions));
    }
    if presets.is_empty() { return Err("SF2 has no usable presets".into()); }
    Ok(Bank { path: path.to_path_buf(), samples, presets, names })
}

/// One flat region from a preset zone (added) over an instrument zone (absolute).
fn region(p: &Zone, i: &Zone, sh: (u32, u32, u32, u32, u32, u32, u8, i8)) -> Option<Region> {
    let (sample, st, en, ls, le, rate, root, corr) = sh;
    let (pk, ik, pv, iv) = (p.range(G_KEYRANGE), i.range(G_KEYRANGE), p.range(G_VELRANGE), i.range(G_VELRANGE));
    let (klo, khi, vlo, vhi) = (pk.0.max(ik.0), pk.1.min(ik.1), pv.0.max(iv.0), pv.1.min(iv.1));
    if klo > khi || vlo > vhi { return None; }
    // a generator's value: instrument (or default) plus preset
    let defaults = |g: usize| -> i32 {
        match g { 8 => 13500, 21 | 23 | 25 | 26 | 27 | 28 | 30 | 33 | 34 | 35 | 36 | 38 => -12000, 56 => 100, 46 | 47 | 58 => -1, _ => 0 }
    };
    let iv_ = |g: usize| -> i32 { i.g[g].map_or(defaults(g), |v| v as i32) };
    let v = |g: usize| -> f32 { (iv_(g) + p.g[g].map_or(0, |v| v as i32)) as f32 };
    let tc = |g: usize| -> f32 { let x = v(g); if x <= -12000.0 { Env::INSTANT } else { x } };
    let mut r = Region::new();
    r.key_lo = klo; r.key_hi = khi; r.vel_lo = vlo; r.vel_hi = vhi;
    r.sample = sample;
    r.rate = rate;
    let frames = en - st;
    // address offsets (instrument level only, as the spec says)
    let off = |fine: usize, coarse: usize| -> i64 { iv_(fine) as i64 + iv_(coarse) as i64 * 32768 };
    let clamp = |x: i64| -> u32 { x.clamp(0, frames as i64) as u32 };
    r.start = clamp(off(0, 4));
    r.end = clamp(frames as i64 + off(1, 12));
    r.loop_start = clamp(ls as i64 - st as i64 + off(2, 45));
    r.loop_end = clamp(le as i64 - st as i64 + off(3, 50));
    r.loop_mode = match iv_(54) & 3 { 1 => LoopMode::Loop, 3 => LoopMode::UntilRelease, _ => LoopMode::None };
    if r.loop_end <= r.loop_start + 1 || r.start >= r.end { r.loop_mode = LoopMode::None; }
    if r.start >= r.end { return None; }
    let ork = iv_(58);
    r.root = if (0..=127).contains(&ork) { ork as u8 } else if root <= 127 { root } else { 60 };
    r.tune = v(51) * 100.0 + v(52) + corr as f32;
    r.scale_tune = v(56);
    // EMU-style: attenuation counts 0.4 (what banks are voiced against, as FluidSynth does)
    r.gain_db = -(v(48).max(0.0) * 0.04);
    r.pan = (v(17) / 500.0).clamp(-1.0, 1.0);
    r.env_range = 100.0;
    r.vol = Env {
        delay: tc(33), attack: tc(34), hold: tc(35), decay: tc(36), sustain: (v(37) / 10.0).clamp(0.0, 144.0), release: tc(38),
        key_hold: -v(39), key_decay: -v(40), key_center: 60.0, vel_attack: 0.0,
    };
    r.modenv = Env {
        delay: tc(25), attack: tc(26), hold: tc(27), decay: tc(28), sustain: 1.0 - (v(29) / 1000.0).clamp(0.0, 1.0), release: tc(30),
        key_hold: -v(31), key_decay: -v(32), key_center: 60.0, vel_attack: 0.0,
    };
    let hz = |c: f32| (8.176 * (c / 1200.0).exp2()).clamp(0.01, 100.0);
    r.mod_lfo = bank::Lfo { freq: hz(v(22)), delay: bank::secs(tc(21)) };
    r.vib_lfo = bank::Lfo { freq: hz(v(24)), delay: bank::secs(tc(23)) };
    r.mod_lfo_pitch = v(5);
    r.vib_lfo_pitch = v(6);
    r.modenv_pitch = v(7);
    r.fc = v(8);
    r.q_db = (v(9) / 10.0).clamp(0.0, 96.0);
    r.mod_lfo_fc = v(10);
    r.modenv_fc = v(11);
    r.mod_lfo_vol = v(13) / 10.0;
    // the channel's CC91 / CC93 send (the default modulators), raised by the bank's own send
    r.chorus = 1.0 + (v(15) / 1000.0).clamp(0.0, 1.0);
    r.reverb = 1.0 + (v(16) / 1000.0).clamp(0.0, 1.0);
    r.excl = iv_(57).max(0) as u16;
    // the mod wheel: the default modulator (CC1 → vibrato LFO pitch, 50 cents) unless the bank says otherwise
    r.cc1_pitch = 50.0;
    r.cc1_vib = true;
    if let Some((dst, amt)) = i.cc1 { r.cc1_pitch = amt as f32; r.cc1_vib = dst == 6; }
    if let Some((_, amt)) = p.cc1 { r.cc1_pitch += amt as f32; }
    Some(r)
}
