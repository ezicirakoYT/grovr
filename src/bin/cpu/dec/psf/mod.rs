//! PlayStation Sound Format (.psf, and .minipsf with its .psflib libraries): a PlayStation game's sound driver and
//! music, ripped as a PS-X EXE that plays one song when run. Played by emulating the console's CPU and hardware
//! (cpu.rs), its sound chip (spu.rs) and the BIOS calls the driver makes (bios.rs; no BIOS image is used).
//!
//! The file: "PSF", version 01h, then three 32-bit sizes / checks (reserved area size, compressed program size, CRC-32
//! of the compressed program), the reserved area (unused by PSF1), the program (zlib: a PS-X EXE), then optionally
//! "[TAG]" and up to 50000 bytes of "name=value" lines (names case-insensitive, a repeated name continues the value on a
//! new line; UTF-8 when there's a `utf8` tag, else as other rips here: UTF-8, Shift-JIS or Latin-1, whichever reads).
//!
//! A minipsf names libraries: `_lib` is loaded first (recursively, by the same rules), then the file's own program on
//! top, then `_lib2`, `_lib3`, … in turn (the psf_format.txt order). Paths are relative to the naming file. Each
//! program's text goes to its load address; the first program loaded gives the start address, stack and global
//! pointer. The video rate (it paces VBlank, and so drivers timed by it) is the top file's `_refresh` tag (50 / 60),
//! else a library's, else the region named in the first program header that names one ("Europe" 50 Hz, Japan / North
//! America 60 Hz), else 60.
//!
//! Length: `length` then a fade-out over `fade` (both "[[h:]m:]s[.fff]"); the output ends after the fade. Untagged
//! files play 2:50 then fade over 10 s, 3:00 in all (the defaults of the common PSF players). `volume` scales the
//! output (a plain factor, 1.0 by default). Tags: title, artist, game → album, year, genre, track.
//!
//! Seeking runs the emulation from the start without producing output (there is no other way to the state at a time);
//! the result is the same frames a decode from the start gives there. Machine snapshots taken every 30 s along the
//! way (playing or seeking; the last two files, ≤ 8 each, ~2.6 MB apiece) let later seeks start from the nearest one.
mod bios;
mod cpu;
mod spu;
#[cfg(test)]
mod tests;

use super::vgm::inflate;
use super::{tags, Info, Stream};
use cpu::{Psx, RAM_SIZE, SAMPLE_CYCLES};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

pub const EXTS: &[&str] = &["psf", "minipsf"];

const RATE: u32 = 44100;
/// Frames handed out per `read`.
const CHUNK: usize = 4096;
const DEFAULT_LEN_MS: u64 = 170_000;
const DEFAULT_FADE_MS: u64 = 10_000;
const MAX_TAG: usize = 50_000;
/// Library nesting deeper than this is a loop.
const MAX_DEPTH: u32 = 10;
/// Frames between seek snapshots (30 s), and how many are kept.
const SNAP_EVERY: u64 = 30 * RATE as u64;
const SNAPS_PER_FILE: usize = 8;
const SNAP_FILES: usize = 2;
/// The largest file read (a PSF1 program fits in 2 MB; compression only shrinks it).
const MAX_FILE: u64 = 16 << 20;

// ---------------------------------------------------------------- the container

type Tags = Vec<(String, String)>;

fn le32(b: &[u8], at: usize) -> u32 { b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])) }

fn crc32(b: &[u8]) -> u32 {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, v) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
            *v = c;
        }
        t
    });
    !b.iter().fold(!0u32, |c, &x| t[((c ^ x as u32) & 0xFF) as usize] ^ (c >> 8))
}

/// The tag lines after "[TAG]".
fn parse_tags(b: &[u8]) -> Tags {
    let b = &b[..b.len().min(MAX_TAG)];
    let lines: Vec<&[u8]> = b.split(|&c| c == b'\n').collect();
    let trim = |s: &[u8]| -> Vec<u8> {
        let s = &s[s.iter().position(|&c| c > b' ').unwrap_or(s.len())..];
        s[..s.iter().rposition(|&c| c > b' ').map_or(0, |p| p + 1)].to_vec()
    };
    let utf8 = lines.iter().any(|l| l.split(|&c| c == b'=').next().map_or(false, |k| trim(k).eq_ignore_ascii_case(b"utf8")));
    let mut out: Tags = Vec::new();
    for l in lines {
        let Some(eq) = l.iter().position(|&c| c == b'=') else { continue };
        let (k, v) = (trim(&l[..eq]), trim(&l[eq + 1..]));
        if k.is_empty() { continue; }
        let k = String::from_utf8_lossy(&k).to_ascii_lowercase();
        let v = if utf8 { String::from_utf8_lossy(&v).into_owned() } else { super::spc::text(&v) };
        match out.iter_mut().find(|t| t.0 == k) {
            Some(t) => {
                t.1.push('\n');
                t.1.push_str(&v);
            }
            None => out.push((k, v)),
        }
    }
    out
}

fn tag<'a>(t: &'a Tags, k: &str) -> Option<&'a str> { t.iter().find(|x| x.0 == k).map(|x| x.1.as_str()) }

/// "[[h:]m:]s[.fff]" (a comma works as the decimal point) in ms.
fn parse_time(s: &str) -> Option<u64> {
    let s = s.trim().replace(',', ".");
    if s.is_empty() { return None; }
    let mut secs = 0f64;
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() > 3 { return None; }
    for (i, p) in parts.iter().enumerate() {
        let v: f64 = if i + 1 == parts.len() { p.trim().parse().ok()? } else { p.trim().parse::<u64>().ok()? as f64 };
        if !v.is_finite() || v < 0.0 { return None; }
        secs = secs * 60.0 + v;
    }
    Some((secs * 1000.0).round() as u64)
}

/// The play time before the fade and the fade, in ms.
fn timing(t: &Tags) -> (u64, u64) {
    match tag(t, "length").and_then(parse_time) {
        Some(l) if l > 0 => (l, tag(t, "fade").and_then(parse_time).unwrap_or(0)),
        _ => (DEFAULT_LEN_MS, DEFAULT_FADE_MS),
    }
}

/// A PSF file: its PS-X EXE (decompressed) and tags.
struct PsfFile {
    exe: Vec<u8>,
    tags: Tags,
}

fn parse(d: &[u8]) -> Result<PsfFile, String> {
    if d.len() < 16 || &d[..3] != b"PSF" { return Err("not a PSF file".into()); }
    if d[3] != 0x01 { return Err(format!("PSF version {:02X}h is not a PlayStation rip", d[3])); }
    let (rsize, psize, crc) = (le32(d, 4) as usize, le32(d, 8) as usize, le32(d, 12));
    let p0 = 16usize.checked_add(rsize).filter(|&p| p <= d.len()).ok_or("truncated PSF file")?;
    let p1 = p0.checked_add(psize).filter(|&p| p <= d.len()).ok_or("truncated PSF file")?;
    let prog = &d[p0..p1];
    let exe = if prog.is_empty() {
        Vec::new()
    } else {
        if crc32(prog) != crc { return Err("PSF program damaged (CRC mismatch)".into()); }
        // zlib: deflate, no preset dictionary
        if prog.len() < 2 || prog[0] & 0x0F != 8 || prog[1] & 0x20 != 0 || (prog[0] as u32 * 256 + prog[1] as u32) % 31 != 0 { return Err("PSF program isn't zlib data".into()); }
        inflate::inflate(&prog[2..], RAM_SIZE + 0x800)
    };
    let tags = match d.get(p1..p1 + 5) {
        Some(b"[TAG]") => parse_tags(&d[p1 + 5..]),
        _ => Vec::new(),
    };
    Ok(PsfFile { exe, tags })
}

fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    let len = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?.len();
    if len > MAX_FILE { return Err("PSF file too large".into()); }
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// What loading a file and its libraries gathers.
struct Load {
    ram: Vec<u8>,
    /// the first program's start: pc, sp, gp
    start: Option<(u32, u32, u32)>,
    region: Option<u32>,
    lib_refresh: Option<u32>,
}

fn refresh_tag(t: &Tags) -> Option<u32> { tag(t, "_refresh").and_then(|v| v.trim().parse::<u32>().ok()).filter(|r| (40..=80).contains(r)) }

fn load(path: &Path, depth: u32, st: &mut Load) -> Result<Tags, String> {
    if depth > MAX_DEPTH { return Err("PSF libraries nested too deep".into()); }
    let f = parse(&read_file(path)?)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    if depth > 0 && st.lib_refresh.is_none() { st.lib_refresh = refresh_tag(&f.tags); }
    if let Some(lib) = tag(&f.tags, "_lib") { load(&dir.join(lib.trim()), depth + 1, st)?; }
    upload(&f.exe, st)?;
    for n in 2.. {
        let Some(lib) = tag(&f.tags, &format!("_lib{n}")) else { break };
        load(&dir.join(lib.trim()), depth + 1, st)?;
    }
    Ok(f.tags)
}

/// A PS-X EXE's text into RAM; the first one's registers, and the region.
fn upload(exe: &[u8], st: &mut Load) -> Result<(), String> {
    if exe.is_empty() { return Ok(()); }
    if exe.len() < 0x800 { return Err("PSF program too short".into()); }
    let addr = (le32(exe, 0x18) & 0x1F_FFFF) as usize;
    let text = &exe[0x800..];
    let n = text.len().min(RAM_SIZE - addr);
    st.ram[addr..addr + n].copy_from_slice(&text[..n]);
    if st.start.is_none() {
        let (s_addr, s_size) = (le32(exe, 0x30), le32(exe, 0x34));
        let sp = if s_addr != 0 { s_addr.wrapping_add(s_size) } else { 0x801F_FF00 };
        st.start = Some((le32(exe, 0x10), sp, le32(exe, 0x14)));
    }
    if st.region.is_none() {
        let h = &exe[0x4C..0x800];
        let has = |w: &[u8]| h.windows(w.len()).any(|x| x.eq_ignore_ascii_case(w));
        st.region = if has(b"Europe") { Some(50) } else if has(b"Japan") || has(b"North America") { Some(60) } else { None };
    }
    Ok(())
}

/// The machine with the file and its libraries loaded, ready to run; and the file's own tags.
fn machine(path: &Path) -> Result<(Box<Psx>, Tags), String> {
    let mut st = Load { ram: vec![0; RAM_SIZE], start: None, region: None, lib_refresh: None };
    let tags = load(path, 0, &mut st)?;
    let (pc, sp, gp) = st.start.ok_or("PSF file without a program")?;
    let refresh = refresh_tag(&tags).or(st.lib_refresh).or(st.region).unwrap_or(60);
    let mut m = Box::new(Psx::new(refresh));
    m.ram.copy_from_slice(&st.ram);
    m.boot(pc, sp, gp);
    Ok((m, tags))
}

// ---------------------------------------------------------------- seek snapshots

/// A file as it was: path, length, modification time.
type Key = (PathBuf, u64, Option<SystemTime>);
/// (frame, the cycle its sample was due, the machine before it)
type Snap = (u64, u64, Box<Psx>);
static SNAPS: Mutex<Vec<(Key, Vec<Snap>)>> = Mutex::new(Vec::new());

fn file_key(path: &Path) -> Option<Key> {
    let m = std::fs::metadata(path).ok()?;
    Some((path.to_path_buf(), m.len(), m.modified().ok()))
}

/// The latest snapshot at or before `frame`.
fn snap_before(key: &Key, frame: u64) -> Option<Snap> {
    let mut all = SNAPS.lock().ok()?;
    let i = all.iter().position(|(k, _)| k == key)?;
    let e = all.remove(i);
    let found = e.1.iter().filter(|s| s.0 <= frame).max_by_key(|s| s.0).map(|s| (s.0, s.1, s.2.clone()));
    all.push(e);
    found
}

fn snap_save(key: &Key, frame: u64, due: u64, m: &Psx) {
    let Ok(mut all) = SNAPS.lock() else { return };
    let i = match all.iter().position(|(k, _)| k == key) {
        Some(i) => i,
        None => {
            if all.len() >= SNAP_FILES { all.remove(0); }
            all.push((key.clone(), Vec::new()));
            all.len() - 1
        }
    };
    let list = &mut all[i].1;
    if list.len() < SNAPS_PER_FILE && !list.iter().any(|s| s.0 == frame) { list.push((frame, due, Box::new(m.clone()))); }
}

// ---------------------------------------------------------------- stream

struct Psf {
    m: Box<Psx>,
    /// the next frame, the end, and where the fade starts
    frame: u64,
    total: u64,
    fade_at: u64,
    vol: f32,
    /// the CPU cycle the last sample was due
    due: u64,
    key: Option<Key>,
}

impl Psf {
    /// The sample of frame `self.frame` (the caller moves `frame` on).
    #[inline]
    fn sample(&mut self) -> (i16, i16) {
        if self.frame > 0 && self.frame % SNAP_EVERY == 0 {
            if let Some(k) = &self.key { snap_save(k, self.frame, self.due, &self.m); }
        }
        self.due += SAMPLE_CYCLES;
        self.m.run(self.due);
        let s = self.m.spu.tick();
        self.m.spu_irq();
        s
    }
}

impl Stream for Psf {
    fn rate(&self) -> u32 { RATE }
    fn channels(&self) -> u16 { 2 }
    fn bits(&self) -> u16 { 16 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.frame >= self.total { return false; }
        let n = (self.total - self.frame).min(CHUNK as u64);
        out.reserve(n as usize * 2);
        let fade_len = (self.total - self.fade_at).max(1) as f32;
        for _ in 0..n {
            let (l, r) = self.sample();
            let g = if self.frame >= self.fade_at { self.vol * (self.total - self.frame) as f32 / fade_len } else { self.vol };
            let k = g * (1.0 / 32768.0);
            out.push((l as f32 * k).clamp(-1.0, 1.0));
            out.push((r as f32 * k).clamp(-1.0, 1.0));
            self.frame += 1;
        }
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (mut m, tags) = machine(path)?;
    let (len_ms, fade_ms) = timing(&tags);
    let ms_frames = |ms: u64| ms * RATE as u64 / 1000;
    let total = ms_frames(len_ms + fade_ms);
    let vol = tag(&tags, "volume").and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite()).unwrap_or(1.0);
    let want = if at.is_finite() && at > 0.0 { ((at * RATE as f64).round() as u64).min(total) } else { 0 };
    let key = file_key(path);
    let (mut frame, mut due) = (0, 0);
    if let Some((f, d, snap)) = key.as_ref().and_then(|k| snap_before(k, want)) {
        (frame, due, m) = (f, d, snap);
    }
    let mut s = Psf { m, frame, total, fade_at: ms_frames(len_ms), vol, due, key };
    while s.frame < want {
        s.sample();
        s.frame += 1;
    }
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut h = [0u8; 16];
    f.read_exact(&mut h).ok()?;
    if &h[..4] != b"PSF\x01" { return None; }
    let at = 16 + le32(&h, 4) as u64 + le32(&h, 8) as u64;
    let mut t = Vec::new();
    if at + 5 <= size {
        f.seek(SeekFrom::Start(at)).ok()?;
        f.take(5 + MAX_TAG as u64).read_to_end(&mut t).ok()?;
    }
    let tags = if t.starts_with(b"[TAG]") { parse_tags(&t[5..]) } else { Vec::new() };
    Some(info(&tags))
}

fn info(t: &Tags) -> Info {
    let (len_ms, fade_ms) = timing(t);
    let mut i = Info { secs: (len_ms + fade_ms) as f64 / 1000.0, ..Default::default() };
    for (k, key) in [("title", "title"), ("artist", "artist"), ("game", "album"), ("year", "year"), ("genre", "genre"), ("track", "track")] {
        if let Some(v) = tag(t, k) { tags::set(&mut i, key, v.lines().next().unwrap_or("")); }
    }
    i
}
