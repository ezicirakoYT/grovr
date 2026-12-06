//! The instrument bank both sound-bank readers (DLS, SF2) produce: presets of flat regions (one sample with its
//! key / velocity range, tuning, loop, envelopes and LFOs), and a pool of samples read from the bank file only
//! when a song first needs them (then kept for the next song). One bank is loaded per process and shared.
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// An envelope's times are in timecents (seconds = 2^(tc/1200); ≤ −12000 is instant). For the volume envelope
/// `sustain` is an attenuation in dB, for the modulation envelope a level 0…1.
#[derive(Clone, Copy, Debug)]
pub struct Env {
    pub delay: f32, pub attack: f32, pub hold: f32, pub decay: f32, pub sustain: f32, pub release: f32,
    /// Timecents added per key above `key_center` to hold / decay (SF2 keynumTo…, DLS key number → EG).
    pub key_hold: f32, pub key_decay: f32, pub key_center: f32,
    /// Timecents added to the attack at full velocity (DLS velocity → EG attack), scaled by vel/128.
    pub vel_attack: f32,
}
impl Env {
    pub const INSTANT: f32 = -32768.0;
    pub const fn new(sustain: f32) -> Env {
        Env { delay: Self::INSTANT, attack: Self::INSTANT, hold: Self::INSTANT, decay: Self::INSTANT, sustain, release: Self::INSTANT, key_hold: 0.0, key_decay: 0.0, key_center: 0.0, vel_attack: 0.0 }
    }
}
pub fn secs(tc: f32) -> f32 { if tc <= -12000.0 { 0.0 } else { (tc.min(8000.0) / 1200.0).exp2() } }

#[derive(Clone, Copy, Debug)]
pub struct Lfo { pub freq: f32, pub delay: f32 }

/// How a region's sample loops: not at all, all the time, or until the key is released (then plays out).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LoopMode { None, Loop, UntilRelease }

#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub key_lo: u8, pub key_hi: u8, pub vel_lo: u8, pub vel_hi: u8,
    pub sample: u32,
    /// The sample's own rate (Hz).
    pub rate: u32,
    pub root: u8,
    /// Cents added to the pitch, and cents per key away from the root (100 normally).
    pub tune: f32, pub scale_tune: f32,
    /// Static gain in dB (≤ 0 normally), and pan −1 (left) … 1 (right).
    pub gain_db: f32, pub pan: f32,
    pub loop_mode: LoopMode,
    /// Sample frames: playback starts at `start`, ends at `end`; the loop is [loop_start, loop_end).
    pub start: u32, pub end: u32, pub loop_start: u32, pub loop_end: u32,
    pub vol: Env, pub modenv: Env,
    /// The "range" of the volume envelope's decay and release times: dB they cover (96 DLS, 100 SF2).
    pub env_range: f32,
    pub mod_lfo: Lfo, pub vib_lfo: Lfo,
    /// Cents of pitch from each LFO and from the modulation envelope; dB of tremolo from the modulation LFO.
    pub mod_lfo_pitch: f32, pub vib_lfo_pitch: f32, pub modenv_pitch: f32, pub mod_lfo_vol: f32,
    /// Filter cutoff (absolute cents; ≥ 13500 = no filter), its resonance (dB), and modulation of it (cents).
    pub fc: f32, pub q_db: f32, pub mod_lfo_fc: f32, pub modenv_fc: f32,
    /// Cents of vibrato the mod wheel (CC1) adds at full, and on which LFO (true: the vibrato LFO).
    pub cc1_pitch: f32, pub cc1_vib: bool,
    /// Exclusive class (hi-hats: a new note in the class cuts the others); 0 = none.
    pub excl: u16,
    /// Effect sends the bank sets (0…1), multiplied with the channel's CC91 / CC93.
    pub reverb: f32, pub chorus: f32,
}
impl Region {
    pub fn new() -> Region {
        Region {
            key_lo: 0, key_hi: 127, vel_lo: 0, vel_hi: 127, sample: 0, rate: 44100, root: 60, tune: 0.0, scale_tune: 100.0,
            gain_db: 0.0, pan: 0.0, loop_mode: LoopMode::None, start: 0, end: 0, loop_start: 0, loop_end: 0,
            vol: Env::new(0.0), modenv: Env::new(1.0), env_range: 96.0,
            mod_lfo: Lfo { freq: 5.0, delay: 0.0 }, vib_lfo: Lfo { freq: 5.0, delay: 0.0 },
            mod_lfo_pitch: 0.0, vib_lfo_pitch: 0.0, modenv_pitch: 0.0, mod_lfo_vol: 0.0,
            fc: 13500.0, q_db: 0.0, mod_lfo_fc: 0.0, modenv_fc: 0.0, cc1_pitch: 0.0, cc1_vib: false, excl: 0,
            reverb: 1.0, chorus: 1.0,
        }
    }
}

/// Sample data in the bank file: mono, 8-bit unsigned or 16-bit signed little-endian PCM.
pub struct Sample {
    pub at: u64,
    pub frames: u32,
    pub bits: u8,
    /// Byte stride between frames (2 for 16-bit mono; more when only one channel of a stereo wave is used).
    pub stride: u8,
    data: OnceLock<Option<Arc<[i16]>>>,
}
impl Sample {
    pub fn new(at: u64, frames: u32, bits: u8, stride: u8) -> Sample { Sample { at, frames, bits, stride, data: OnceLock::new() } }
}

/// The key of a preset: drum kit flag, bank (CC0 MSB) and program.
pub fn key(drum: bool, bank: u8, prog: u8) -> u32 { (drum as u32) << 16 | (bank as u32) << 8 | prog as u32 }

pub struct Bank {
    pub path: PathBuf,
    pub samples: Vec<Sample>,
    pub presets: HashMap<u32, Arc<Vec<Region>>>,
    /// Preset names (for reports).
    #[cfg_attr(not(test), allow(dead_code))]
    pub names: HashMap<u32, String>,
}
impl Bank {
    /// The preset for a channel's bank / program: the exact one, else the bank-0 one (GS variation → capital
    /// tone), else for drums the standard kit.
    pub fn find(&self, drum: bool, bank: u8, prog: u8) -> Option<&Arc<Vec<Region>>> {
        self.presets.get(&key(drum, bank, prog))
            .or_else(|| self.presets.get(&key(drum, 0, prog)))
            .or_else(|| if drum { self.presets.get(&key(true, 0, 0)) } else { None })
    }
    /// A sample's data (read from the bank file the first time), padded with 4 zeros for the interpolator.
    pub fn sample(&self, i: u32) -> Option<Arc<[i16]>> {
        let s = self.samples.get(i as usize)?;
        s.data.get_or_init(|| read_sample(&self.path, s)).clone()
    }
}

fn read_sample(path: &Path, s: &Sample) -> Option<Arc<[i16]>> {
    let mut f = File::open(path).ok()?;
    f.seek(SeekFrom::Start(s.at)).ok()?;
    let bytes_per = (s.bits as usize / 8).max(1);
    let n = s.frames as usize;
    let len = (n.saturating_sub(1)) * s.stride as usize + bytes_per;
    let mut raw = vec![0u8; if n == 0 { 0 } else { len }];
    // a short read (a truncated bank) keeps what's there
    let got = f.read(&mut raw).ok()?;
    let mut got_total = got;
    while got_total < raw.len() {
        match f.read(&mut raw[got_total..]) { Ok(0) | Err(_) => break, Ok(k) => got_total += k }
    }
    let mut v = Vec::with_capacity(n + 4);
    for i in 0..n {
        let o = i * s.stride as usize;
        if o + bytes_per > got_total { v.push(0); continue; }
        v.push(if s.bits == 8 { ((raw[o] as i16) - 128) << 8 } else { i16::from_le_bytes([raw[o], raw[o + 1]]) });
    }
    v.extend([0i16; 4]);
    Some(v.into())
}

/// The bank to use: `soundfont.sf2` next to the program when there is one, else Windows' gm.dls. Loaded once
/// (re-read only if that file changes) and shared by every song.
pub fn get() -> Result<Arc<Bank>, String> {
    static CACHE: Mutex<Option<(PathBuf, Option<std::time::SystemTime>, u64, Arc<Bank>)>> = Mutex::new(None);
    let sf2 = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("soundfont.sf2"))).filter(|p| p.is_file());
    let path = match sf2 {
        Some(p) => p,
        None => {
            let win = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
            win.join(r"System32\drivers\gm.dls")
        }
    };
    let meta = std::fs::metadata(&path).map_err(|e| format!("no sound bank ({}): {e}", path.display()))?;
    let (mtime, len) = (meta.modified().ok(), meta.len());
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((p, m, l, b)) = c.as_ref() {
        if *p == path && *m == mtime && *l == len { return Ok(b.clone()); }
    }
    let b = Arc::new(load(&path)?);
    *c = Some((path, mtime, len, b.clone()));
    Ok(b)
}

/// Reads a bank file's structure (not its samples) by its contents: RIFF "DLS " or RIFF "sfbk".
pub fn load(path: &Path) -> Result<Bank, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut h = [0u8; 12];
    f.read_exact(&mut h).map_err(|_| "sound bank too short")?;
    if &h[0..4] != b"RIFF" { return Err("sound bank is not RIFF".into()); }
    match &h[8..12] {
        b"DLS " => super::dls::load(path),
        b"sfbk" => super::sf2::load(path),
        _ => Err("unknown sound bank type".into()),
    }
}

/// RIFF chunk walking over a byte slice: (id, body start, body length) within [from, to).
pub fn chunks(d: &[u8], from: usize, to: usize) -> impl Iterator<Item = ([u8; 4], usize, usize)> + '_ {
    let to = to.min(d.len());
    let mut o = from;
    std::iter::from_fn(move || {
        if o + 8 > to { return None; }
        let id = [d[o], d[o + 1], d[o + 2], d[o + 3]];
        let sz = u32::from_le_bytes([d[o + 4], d[o + 5], d[o + 6], d[o + 7]]) as usize;
        let body = o + 8;
        let len = sz.min(to - body);
        o = body.saturating_add(sz).saturating_add(sz & 1);
        Some((id, body, len))
    })
}
