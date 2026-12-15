//! Grovr's own decoders, one file per format, all with the same shape. Playback (audio.rs) opens them through
//! `open`, the library scan (scan.rs) reads their tags through `probe`, and `EXTS` lists what they play.
//!
//! A format module provides:
//!   pub const EXTS: &[&str]                                   its file extensions, lower case, no dot
//!   pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String>
//!       the stream positioned so its next frame is the one at `at` seconds, and that frame's index
//!       (round(at × rate), clamped to the length): seeking must land on exactly that frame
//!   pub fn probe(path: &Path) -> Option<Info>                 tags, length, art (no audio decoded)
//! and is listed in REGISTRY below.
//!
//! Files that hold several songs (game music: NSF, GBS, …) also list a song counter in SUBS. The library then has one
//! track per song, its path "<file>?<n>" (n from 1; '?' can't appear in a Windows file name): open and probe get that
//! path and read the song number with `split_sub`; Info.title / Info.track / Info.secs describe that one song.
use std::path::{Path, PathBuf};

pub mod tags;
pub mod tracker;
pub mod nsf;
pub mod vgm;
pub mod midi;
pub mod gbs;
pub mod spc;
pub mod opus;
pub mod aac;
pub mod speech;
pub mod atrac;
pub mod wma;
pub mod ac3;
pub mod cri;
pub mod nintendo;
pub mod musepack;
pub mod ofr;
pub mod dts;
pub mod ape;
pub mod als;
pub mod wmalossless;
pub mod tak;
pub mod dsdiff;
pub mod wavpack;
pub mod truehd;
pub mod caf;
pub mod shorten;
pub mod aiff;
pub mod wav64;
pub mod tta;
pub mod psf;
pub mod gsf;

/// Tags, length and embedded art of a file, for the library scan. Absent values stay empty / 0 / None.
#[derive(Default, Clone, Debug)]
pub struct Info {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub year: String,
    /// As tagged (several may be in one, "Rock;Metalcore": the scanner splits them).
    pub genre: String,
    pub track: u32,
    pub disc: u32,
    /// The length in seconds (exact: frames / rate).
    pub secs: f64,
    /// The first embedded picture (JPEG or PNG bytes).
    pub art: Option<Vec<u8>>,
    /// ReplayGain in dB and peaks as linear amplitude.
    pub rg_track_gain: Option<f32>,
    pub rg_track_peak: Option<f32>,
    pub rg_album_gain: Option<f32>,
    pub rg_album_peak: Option<f32>,
}

/// A decoder's output: interleaved f32 frames at full scale ±1.0 (an n-bit integer sample x becomes x / 2^(n-1),
/// exactly, so a bit-perfect output can turn it back).
pub trait Stream: Send {
    fn rate(&self) -> u32;
    fn channels(&self) -> u16;
    /// The source's integer bit depth (8…32); 0 for anything that isn't integer PCM underneath (float, DSD).
    fn bits(&self) -> u16;
    /// Appends the next chunk of whole frames (a few thousand at most); false at the end, with nothing appended.
    fn read(&mut self, out: &mut Vec<f32>) -> bool;
}

type Open = fn(&Path, f64) -> Result<(Box<dyn Stream>, u64), String>;
type Probe = fn(&Path) -> Option<Info>;

/// The formats: (extensions, open, probe). Each format module adds its line here.
const REGISTRY: &[(&[&str], Open, Probe)] = &[
    (tracker::EXTS, tracker::open, tracker::probe),
    (nsf::EXTS, nsf::open, nsf::probe),
    (vgm::EXTS, vgm::open, vgm::probe),
    (midi::EXTS, midi::open, midi::probe),
    (gbs::EXTS, gbs::open, gbs::probe),
    (spc::EXTS, spc::open, spc::probe),
    (opus::EXTS, opus::open, opus::probe),
    (aac::EXTS, aac::open, aac::probe),
    (speech::EXTS, speech::open, speech::probe),
    (atrac::EXTS, atrac::open, atrac::probe),
    (ac3::EXTS, ac3::open, ac3::probe),
    (cri::EXTS, cri::open, cri::probe),
    (nintendo::EXTS, nintendo::open, nintendo::probe),
    (musepack::EXTS, musepack::open, musepack::probe),
    (ofr::EXTS, ofr::open, ofr::probe),
    (dts::EXTS, dts::open, dts::probe),
    (ape::EXTS, ape::open, ape::probe),
    (als::EXTS, als::open, als::probe),
    (wma::EXTS, wma::open, wma::probe), // all .wma: lossy here, lossless handed to wmalossless
    (tak::EXTS, tak::open, tak::probe),
    (dsdiff::EXTS, dsdiff::open, dsdiff::probe),
    (wavpack::EXTS, wavpack::open, wavpack::probe),
    (truehd::EXTS, truehd::open, truehd::probe),
    (caf::EXTS, caf::open, caf::probe),
    (shorten::EXTS, shorten::open, shorten::probe),
    (aiff::EXTS, aiff::open, aiff::probe),
    (wav64::EXTS, wav64::open, wav64::probe),
    (tta::EXTS, tta::open, tta::probe),
    (psf::EXTS, psf::open, psf::probe),
    (gsf::EXTS, gsf::open, gsf::probe),
];

/// The songs-per-file counters: (extensions, how many songs a file holds — 1 when it holds one).
const SUBS: &[(&[&str], fn(&Path) -> u32)] = &[
    (gbs::EXTS, gbs::songs),
    (nsf::EXTS, nsf::songs),
];

/// A track path's file and song number ("<file>?<n>" → (file, Some(n)); a plain file → (file, None)).
pub fn split_sub(path: &Path) -> (PathBuf, Option<u32>) {
    let s = path.to_string_lossy();
    match s.rsplit_once('?') { Some((f, n)) if n.parse::<u32>().is_ok() => (PathBuf::from(f), n.parse().ok()), _ => (path.to_path_buf(), None) }
}
/// The track path of song n (from 1) of a file.
pub fn with_sub(path: &Path, n: u32) -> PathBuf { PathBuf::from(format!("{}?{n}", path.to_string_lossy())) }
/// How many songs a file holds (1 for ordinary files).
pub fn subsongs(path: &Path) -> u32 {
    let Some(ext) = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()) else { return 1 };
    SUBS.iter().find(|r| r.0.contains(&ext.as_str())).map_or(1, |r| (r.1)(path).max(1))
}

fn find(path: &Path) -> Option<&'static (&'static [&'static str], Open, Probe)> {
    let (file, _) = split_sub(path);
    let path = file.as_path();
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    // a .wav that is really RF64 / BW64 / Wave64 (64-bit sizes the plain WAV reader can't follow), or Sony ATRAC
    let ext = if ext == "wav" { if wav64::sniff(path) { "w64".to_string() } else if atrac::sniff_wav(path) { "at3".to_string() } else { return None } } else { ext };
    // an .ogg / .oga whose first stream is Opus or Speex (Vorbis stays with symphonia)
    let ext = if matches!(ext.as_str(), "ogg" | "oga") { if opus::sniff_ogg(path) { "opus".to_string() } else if speech::sniff_ogg(path) { "spx".to_string() } else { return None } } else { ext };
    // a Matroska / WebM file whose audio is Opus (Vorbis and FLAC ones stay with symphonia)
    let ext = if matches!(ext.as_str(), "webm" | "mka" | "mkv") { if opus::sniff_mkv(path) { "opus".to_string() } else { return None } } else { ext };
    // an .mp4 / .m4a / .m4b holding MPEG-4 ALS or AAC (ALAC ones stay with symphonia)
    let ext = if matches!(ext.as_str(), "mp4" | "m4a" | "m4b") { if als::sniff_mp4(path) { "als".to_string() } else if aac::sniff_mp4(path) { "aac".to_string() } else { return None } } else { ext };
    REGISTRY.iter().find(|r| r.0.contains(&ext.as_str()))
}

/// Opens a file of one of these formats (None: not one of ours).
pub fn open(path: &Path, at: f64) -> Option<Result<(Box<dyn Stream>, u64), String>> { find(path).map(|r| (r.1)(path, at)) }

/// Tags and length of a file of one of these formats (None: not one of ours, or unreadable).
pub fn probe(path: &Path) -> Option<Info> { find(path).and_then(|r| (r.2)(path)) }

/// Whether this file is one of ours (by its extension, and for .wav by its header).
pub fn claims(path: &Path) -> bool { find(path).is_some() }

/// Whether a file is one of ours (by its extension).
pub fn handles(ext: &str) -> bool { REGISTRY.iter().any(|r| r.0.contains(&ext)) }
/// Every extension Grovr's own decoders take.
pub fn exts() -> impl Iterator<Item = &'static str> { REGISTRY.iter().flat_map(|r| r.0.iter().copied()) }
