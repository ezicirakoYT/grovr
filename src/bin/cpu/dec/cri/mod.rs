//! CRI Middleware audio, as Sega-era and later games ship it: ADX (4-bit ADPCM, header versions 3/4/5, with the
//! type 8 / 9 scale encryption when the key is one of the publicly known ones) and HCA (an MDCT codec, header
//! versions 1.1 to 3.0, unencrypted or with the keyless cipher type 1). The file says which it is, whatever the
//! extension. Both play once through: the header's loop points are ignored, the length is every sample, less the
//! encoder's own padding where the header names it. No tags: probe gives the exact length only.
mod adx;
mod hca;
mod hca_tab;

use super::{Info, Stream};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const EXTS: &[&str] = &["adx", "hca"];

/// Interleaved frames handed out per `read` at most.
pub(crate) const CHUNK: usize = 16384;

enum Kind { Adx, Hca }

fn sniff(path: &Path) -> Result<Kind, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut h = [0u8; 4];
    f.read_exact(&mut h).map_err(|_| "not a CRI ADX / HCA file")?;
    if h[0] == 0x80 && h[1] == 0x00 { return Ok(Kind::Adx); }
    if u32::from_be_bytes(h) & 0x7F7F_7F7F == 0x4843_4100 { return Ok(Kind::Hca); }
    Err("not a CRI ADX / HCA file".into())
}

/// The frame `at` seconds lands on (round(at × rate)), clamped to the length.
pub(crate) fn frame_at(at: f64, rate: u32, len: u64) -> u64 {
    if at.is_finite() && at > 0.0 { ((at * rate as f64).round() as u64).min(len) } else { 0 }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    match sniff(path)? {
        Kind::Adx => adx::open(path, at),
        Kind::Hca => hca::open(path, at),
    }
}

pub fn probe(path: &Path) -> Option<Info> {
    let (frames, rate) = match sniff(path).ok()? {
        Kind::Adx => adx::length(path).ok()?,
        Kind::Hca => hca::length(path).ok()?,
    };
    Some(Info { secs: frames as f64 / rate as f64, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CRI_PROBE=<file>;<file>… prints probe's length in frames against a full decode's (run with --nocapture)
    #[test]
    fn probe_env() {
        let Ok(v) = std::env::var("CRI_PROBE") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let path = Path::new(p);
            let secs = probe(path).map(|i| i.secs);
            let (n, rate) = match open(path, 0.0) {
                Ok((mut s, _)) => {
                    let (mut n, mut v) = (0usize, Vec::new());
                    while { v.clear(); s.read(&mut v) } { n += v.len() / s.channels() as usize; }
                    (n, s.rate())
                }
                Err(e) => { println!("{p}: {e}"); continue; }
            };
            let pf = secs.map(|s| (s * rate as f64).round() as usize);
            println!("{p}: probe {pf:?} frames, decoded {n}{}", if pf == Some(n) { "" } else { "  MISMATCH" });
        }
    }

    /// CRI_SPEED=<file>;… : in-process timings of a full decode, a probe, and opening at 99 % (run with --nocapture)
    #[test]
    fn speed_env() {
        let Ok(v) = std::env::var("CRI_SPEED") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let path = Path::new(p);
            let t = std::time::Instant::now();
            let secs = probe(path).unwrap().secs;
            let tp = t.elapsed().as_secs_f64() * 1e3;
            let t = std::time::Instant::now();
            let (mut s, _) = open(path, 0.0).unwrap();
            let mut v = Vec::with_capacity(CHUNK * 8);
            while { v.clear(); s.read(&mut v) } {}
            let full = t.elapsed().as_secs_f64();
            let t = std::time::Instant::now();
            let (mut s, _) = open(path, secs * 0.99).unwrap();
            v.clear();
            s.read(&mut v);
            let seek = t.elapsed().as_secs_f64() * 1e3;
            println!("{p}: {secs:.1} s audio, full decode {:.0} ms ({:.0}x realtime), probe {tp:.2} ms, open at 99 % + first read {seek:.1} ms", full * 1e3, secs / full);
        }
    }
}
