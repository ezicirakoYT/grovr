//! Writing tags into music files (the tag editor). One writer per tag format, each in its own file:
//!   flac.rs — FLAC (Vorbis comments + PICTURE blocks) and Ogg Vorbis / Opus / Speex (the comment packet)
//!   id3.rs  — ID3v2 for MP3 / MP2 / MP1 / AAC (ADTS), and inside WAV ("id3 " chunk), AIFF ("ID3 " chunk) and DSF
//!   mp4.rs  — MP4 / M4A / M4B metadata (moov.udta.meta.ilst)
//!   ape.rs  — APEv2 for Monkey's Audio, WavPack, Musepack, TAK, OptimFROG, TTA
//! Every writer follows the same rules:
//!   - None leaves a field exactly as it is; Some("") (or Some((0, 0)) for numbers) removes it.
//!   - Tags and frames the edit doesn't name are kept byte for byte (other players' fields, ReplayGain, lyrics…).
//!   - The audio data is never touched: decoding the file before and after gives identical samples.
//!   - Written to a temporary file beside the original, checked, then swapped in (never a half-written file);
//!     when the new tags fit the old space (padding), the file may instead be updated in place.
//!   - Text is Unicode (Japanese titles must survive), dates are kept as given ("2024" or "2024-05-01").
use std::path::Path;

pub mod ape;
pub mod flac;
pub mod id3;
pub mod mp4;

/// What to change. None: leave as it is. Some("") / Some((0, 0)) / Some(None): remove.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Edit {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    /// "2024", or a full date "2024-05-01".
    pub year: Option<String>,
    /// (number, total); a 0 total writes the number alone.
    pub track: Option<(u32, u32)>,
    pub disc: Option<(u32, u32)>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub comment: Option<String>,
    /// The front cover: Some(Some(bytes of a JPEG or PNG)) replaces it, Some(None) removes it.
    pub cover: Option<Option<Vec<u8>>>,
}

impl Edit {
    pub fn is_empty(&self) -> bool { *self == Edit::default() }
}

fn ext(path: &Path) -> String {
    let (p, _) = crate::dec::split_sub(path);
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

/// Whether Grovr can write tags into this file.
pub fn can_write(path: &Path) -> bool {
    matches!(ext(path).as_str(), "flac" | "ogg" | "oga" | "opus" | "spx" | "mp3" | "mp2" | "mp1" | "mpa" | "aac" | "adts" | "wav" | "aif" | "aiff" | "aifc" | "dsf"
        | "m4a" | "m4b" | "mp4" | "ape" | "wv" | "mpc" | "mp+" | "mpp" | "tak" | "ofr" | "tta")
}

/// Writes the edit into the file.
pub fn write(path: &Path, e: &Edit) -> Result<(), String> {
    if e.is_empty() { return Ok(()); }
    let (p, sub) = crate::dec::split_sub(path);
    if sub.is_some() { return Err("one song of a game-music file: its tags can't be changed".into()); }
    match ext(&p).as_str() {
        "flac" => flac::write_flac(&p, e),
        "ogg" | "oga" | "opus" | "spx" => flac::write_ogg(&p, e),
        "mp3" | "mp2" | "mp1" | "mpa" | "aac" | "adts" => id3::write_mp3(&p, e),
        "wav" => id3::write_wav(&p, e),
        "aif" | "aiff" | "aifc" => id3::write_aiff(&p, e),
        "dsf" => id3::write_dsf(&p, e),
        "m4a" | "m4b" | "mp4" => mp4::write(&p, e),
        "ape" | "wv" | "mpc" | "mp+" | "mpp" | "tak" | "ofr" | "tta" => ape::write(&p, e),
        x => Err(format!("tags can't be written into .{x} files")),
    }
}

/// Replaces `path` with `tmp` (a finished file beside it), keeping the original's timestamps where it can.
pub fn swap_in(path: &Path, tmp: &Path) -> Result<(), String> {
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    std::fs::rename(tmp, path).map_err(|e| { let _ = std::fs::remove_file(tmp); format!("couldn't replace the file: {e}") })?;
    if let Some(t) = mtime { if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) { let _ = f.set_modified(t); } }
    Ok(())
}
