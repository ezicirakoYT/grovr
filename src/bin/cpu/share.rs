//! Sharing songs: dragged into an app picked in Settings (Discord, a messenger), a song goes as a small Ogg Opus
//! file that fits the app's upload limit (Discord's 10 MB) instead of its original FLAC; dropped anywhere else
//! (Explorer, a folder), the original goes. Which app a drop lands in is asked when the app reads the drag (the window
//! under the pointer), so one drag works both ways. Songs start converting as the drag starts, so most are ready
//! before the pointer gets there; a conversion is kept (in %TEMP%\Grovr\share, a week) and reused for the same file.
//! Already small lossy files (MP3, AAC, Ogg under the limit) go as they are.
use crate::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
type Res<T> = std::result::Result<T, String>;
use windows::Win32::System::Com::{IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, FORMATETC, STGMEDIUM};

/// Discord's upload limit for everyone (bytes); a conversion aims a little under it (pages, tags and cover ride on top).
pub const LIMIT: u64 = 10_000_000;
const BUDGET: f64 = 9_400_000.0;
const MAX_BR: f64 = 192_000.0; // plenty for Opus (about what transparent needs); a long song gets less to fit
const MIN_BR: f64 = 48_000.0;

/// An app songs are converted for: its program's file name (lower case), the name Settings shows, on or off.
#[derive(Clone, Debug, PartialEq)]
pub struct App { pub exe: String, pub name: String, pub on: bool }
pub fn default_apps() -> Vec<App> { vec![App { exe: "discord.exe".into(), name: "Discord".into(), on: true }] }
/// Saved as lines of exe, name, 1 or 0 (tab-separated).
pub fn save_apps(v: &[App]) -> String { v.iter().map(|a| format!("{}\t{}\t{}", a.exe, a.name, a.on as u8)).collect::<Vec<_>>().join("\n") }
pub fn load_apps(s: &str) -> Vec<App> {
    s.lines().filter_map(|l| { let mut p = l.split('\t'); Some(App { exe: p.next()?.to_string(), name: p.next()?.to_string(), on: p.next()? == "1" }) }).filter(|a| !a.exe.is_empty()).collect()
}

/// A song to share: where it plays from (a game-music song: its file#number), its file, and its tags.
pub struct Item { pub src: PathBuf, pub file: PathBuf, pub title: String, pub artist: String, pub album: String, pub cover: Option<PathBuf>, pub secs: f32 }

/// Songs converting (one thread per core) for a drag; each ends as the file to hand over (its conversion, or the
/// original when it needs none or converting failed).
pub struct Job { items: Vec<Item>, done: Mutex<Vec<Option<PathBuf>>>, cv: Condvar }
impl Job {
    pub fn start(items: Vec<Item>) -> Arc<Job> {
        let n = items.len();
        let job = Arc::new(Job { items, done: Mutex::new(vec![None; n]), cv: Condvar::new() });
        let next = Arc::new(AtomicUsize::new(0));
        let threads = std::thread::available_parallelism().map_or(2, |p| p.get()).min(n).max(1);
        for _ in 0..threads {
            let (job, next) = (job.clone(), next.clone());
            std::thread::spawn(move || loop {
                let i = next.fetch_add(1, Relaxed);
                let Some(it) = job.items.get(i) else { break };
                let p = if keeps(it) { it.file.clone() } else { convert(it).unwrap_or_else(|e| { log(&format!("share: {} -> {e}", it.src.display())); it.file.clone() }) };
                job.done.lock().unwrap()[i] = Some(p);
                job.cv.notify_all();
            });
        }
        job
    }
    /// The files to hand over, once every song is ready (each file once).
    pub fn wait(&self) -> Vec<PathBuf> {
        let mut d = self.done.lock().unwrap();
        while d.iter().any(|x| x.is_none()) { d = self.cv.wait(d).unwrap(); }
        let mut v: Vec<PathBuf> = Vec::new();
        for p in d.iter().flatten() { if !v.contains(p) { v.push(p.clone()); } }
        v
    }
}

/// A song that goes as it is: already a small file every chat plays.
fn keeps(it: &Item) -> bool {
    let ext = it.file.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    it.src == it.file && matches!(ext.as_str(), "mp3" | "m4a" | "aac" | "ogg" | "opus") && std::fs::metadata(&it.file).is_ok_and(|m| m.len() <= LIMIT)
}

fn log(s: &str) { eprintln!("{s}"); }

pub fn share_dir() -> PathBuf { std::env::temp_dir().join("Grovr").join("share") }
/// Conversions not used for a week go (at startup, off the window's thread).
pub fn tidy() {
    std::thread::spawn(|| {
        let Ok(rd) = std::fs::read_dir(share_dir()) else { return };
        let week = std::time::Duration::from_secs(7 * 86400);
        for e in rd.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a > week);
            if old { let _ = std::fs::remove_dir_all(e.path()); }
        }
    });
}

/// A name a file can have: "Artist - Title", without the characters Windows refuses, not too long.
fn file_name(it: &Item) -> String {
    let base = match (it.artist.trim(), it.title.trim()) {
        ("", "") => it.file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "song".into()),
        ("", t) => t.to_string(),
        (a, "") => a.to_string(),
        (a, t) => format!("{a} - {t}"),
    };
    let mut s: String = base.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    if s.chars().count() > 100 { s = s.chars().take(100).collect(); }
    let s = s.trim().trim_end_matches('.').trim().to_string();
    if s.is_empty() { "song".into() } else { s }
}

/// Converts a song (or finds it converted before): its .ogg in a folder of its own, named for the source file and when
/// it last changed, so an edited file converts again.
pub fn convert(it: &Item) -> Res<PathBuf> {
    let meta = std::fs::metadata(&it.file).map_err(|e| e.to_string())?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let mut h: u64 = 0xcbf29ce484222325;
    for b in format!("1|{}|{}|{mtime}", it.src.display(), meta.len()).bytes() { h = (h ^ b as u64).wrapping_mul(0x100000001b3); }
    let dir = share_dir().join(format!("{h:016x}"));
    let out = dir.join(format!("{}.ogg", file_name(it)));
    if out.metadata().is_ok_and(|m| m.len() > 0) { let _ = filetime_touch(&dir); return Ok(out); }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let part = dir.join("converting.part");
    encode(it, &part)?;
    std::fs::rename(&part, &out).map_err(|e| e.to_string())?;
    Ok(out)
}
/// Marks a kept conversion as used (tidy keeps it another week).
fn filetime_touch(dir: &Path) -> std::io::Result<()> { let f = dir.join(".used"); std::fs::write(&f, b"")?; std::fs::remove_file(f) }

/// The cover as a FLAC picture block (what Ogg files carry as METADATA_BLOCK_PICTURE), when it's a small JPEG or PNG.
fn picture(path: &Path) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok().filter(|d| d.len() <= 300_000)?;
    let mime: &[u8] = if data.starts_with(&[0xff, 0xd8]) { b"image/jpeg" } else if data.starts_with(b"\x89PNG") { b"image/png" } else { return None };
    let mut b = Vec::with_capacity(data.len() + 64);
    for v in [3u32, mime.len() as u32] { b.extend(v.to_be_bytes()); }
    b.extend(mime);
    for _ in 0..5 { b.extend(0u32.to_be_bytes()); } // no description; width, height, depth, colours left to the reader
    b.extend((data.len() as u32).to_be_bytes());
    b.extend(data);
    Some(b)
}

fn base64(d: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(d.len().div_ceil(3) * 4);
    for c in d.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 { s.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' }); }
    }
    s
}

/// Ogg pages (RFC 3533) around Opus packets (RFC 7845).
struct Ogg { w: std::io::BufWriter<std::fs::File>, serial: u32, seq: u32, segs: Vec<u8>, body: Vec<u8>, gran: i64, cont: bool, first: bool }
impl Ogg {
    fn crc(b: &[u8]) -> u32 {
        static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
        let t = T.get_or_init(|| std::array::from_fn(|i| { let mut r = (i as u32) << 24; for _ in 0..8 { r = if r & 0x8000_0000 != 0 { (r << 1) ^ 0x04c1_1db7 } else { r << 1 }; } r }));
        b.iter().fold(0u32, |c, &x| (c << 8) ^ t[((c >> 24) as u8 ^ x) as usize])
    }
    /// Writes the page gathered so far (`last`: the stream's end).
    fn flush(&mut self, last: bool) -> std::io::Result<()> {
        if self.segs.is_empty() && !last { return Ok(()); }
        let flags = (self.cont as u8) | if self.first { 2 } else { 0 } | if last { 4 } else { 0 };
        let mut p = Vec::with_capacity(27 + self.segs.len() + self.body.len());
        p.extend(b"OggS\0");
        p.push(flags);
        p.extend(self.gran.to_le_bytes());
        p.extend(self.serial.to_le_bytes());
        p.extend(self.seq.to_le_bytes());
        p.extend([0u8; 4]);
        p.push(self.segs.len() as u8);
        p.extend(&self.segs);
        p.extend(&self.body);
        let c = Self::crc(&p);
        p[22..26].copy_from_slice(&c.to_le_bytes());
        std::io::Write::write_all(&mut self.w, &p)?;
        self.seq += 1;
        self.first = false;
        self.cont = false;
        self.segs.clear();
        self.body.clear();
        self.gran = -1;
        Ok(())
    }
    /// Adds a packet ending at granule `gran`; a long one carries on over pages.
    fn packet(&mut self, pk: &[u8], gran: i64) -> std::io::Result<()> {
        let mut lace: Vec<u8> = vec![255; pk.len() / 255];
        lace.push((pk.len() % 255) as u8);
        let (mut li, mut bi) = (0, 0);
        while li < lace.len() {
            if self.segs.len() == 255 { self.flush(false)?; self.cont = true; }
            let take = (255 - self.segs.len()).min(lace.len() - li);
            let bytes: usize = lace[li..li + take].iter().map(|&v| v as usize).sum();
            self.segs.extend(&lace[li..li + take]);
            self.body.extend(&pk[bi..bi + bytes]);
            li += take;
            bi += bytes;
        }
        self.gran = gran;
        Ok(())
    }
}

/// A windowed-sinc resampler to 48 kHz (Opus's rate): exact phases for the usual rates (160 for 44.1 kHz), 32 taps,
/// each channel in its own buffer (the taps then run over consecutive samples, which the compiler vectorizes).
struct Rs { ch: usize, inr: u64, phases: u64, table: Vec<f32>, buf: Vec<Vec<f32>>, base: u64, n: u64, fed: u64 }
const H: usize = 16;
impl Rs {
    fn new(inr: u32, ch: usize) -> Rs {
        let inr = inr as u64;
        let g = gcd(inr, 48000);
        let phases = (48000 / g).min(4096);
        let fc = (48000.0 / inr as f64).min(1.0) * 0.96; // the cutoff as a share of the input's Nyquist
        let kaiser = |x: f64| { let t = (1.0 - x * x).max(0.0).sqrt(); bessel0(7.0 * t) / bessel0(7.0) };
        let mut table = vec![0f32; phases as usize * 2 * H];
        for p in 0..phases as usize {
            let f = p as f64 / phases as f64;
            let mut v = [0f64; 2 * H];
            for (k, vk) in v.iter_mut().enumerate() {
                let d = k as f64 - (H as f64 - 1.0) - f;
                let s = if d.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * fc * d).sin() / (std::f64::consts::PI * fc * d) };
                *vk = s * kaiser(d / H as f64);
            }
            let sum: f64 = v.iter().sum();
            for (k, x) in v.iter().enumerate() { table[p * 2 * H + k] = (x / sum) as f32; }
        }
        // H-1 frames of silence before the start, so the first output frame sits on the first input frame
        Rs { ch, inr, phases, table, buf: vec![vec![0.0; H - 1]; ch], base: 0, n: 0, fed: 0 }
    }
    fn push(&mut self, x: &[f32]) {
        for (c, b) in self.buf.iter_mut().enumerate() { b.extend(x.iter().skip(c).step_by(self.ch)); }
        self.fed += (x.len() / self.ch) as u64;
    }
    /// Output frames (interleaved) for every position the input so far covers (`end`: no more input, the rest).
    fn pull(&mut self, out: &mut Vec<f32>, end: bool) {
        if end { for b in &mut self.buf { b.extend(std::iter::repeat_n(0.0, H)); } }
        let total = (self.fed * 48000).div_ceil(self.inr);
        let have = self.buf[0].len() as u64; // buf[c][0] is input frame base - (H-1)
        loop {
            if end && self.n >= total { break; }
            let pos = self.n * self.inr;
            let i = pos / 48000; // the input frame at or before this output frame
            if i - self.base + 2 * H as u64 > have { break; } // its last tap isn't in yet
            let p = ((pos % 48000) * self.phases / 48000) as usize;
            let k: &[f32; 2 * H] = self.table[p * 2 * H..(p + 1) * 2 * H].try_into().unwrap();
            let s0 = (i - self.base) as usize;
            for b in &self.buf {
                let x: &[f32; 2 * H] = b[s0..s0 + 2 * H].try_into().unwrap();
                let mut acc = [0f32; 8];
                for t in 0..2 * H { acc[t % 8] += k[t] * x[t]; }
                out.push(acc.iter().sum());
            }
            self.n += 1;
        }
        // input no output frame will need again goes
        let keep_from = ((self.n * self.inr) / 48000).saturating_sub(self.base) as usize;
        if keep_from > 4096 { for b in &mut self.buf { b.drain(..keep_from); } self.base += keep_from as u64; }
    }
}
fn gcd(a: u64, b: u64) -> u64 { if b == 0 { a } else { gcd(b, a % b) } }
fn bessel0(x: f64) -> f64 { let (mut s, mut t) = (1.0, 1.0); for k in 1..30 { t *= (x / 2.0) / k as f64; s += t * t; } s }

/// Decodes the song, resamples it to 48 kHz stereo (mono stays mono), and writes it as Ogg Opus with its tags and
/// cover, at the most bits that keep it under the limit (192 kb/s at most).
fn encode(it: &Item, out: &Path) -> Res<()> {
    use audiopus_sys::*;
    let mut rd = audio::Reader::open(&it.src)?;
    let f = rd.fmt();
    let (ich, och) = (f.ch.max(1) as usize, if f.ch == 1 { 1usize } else { 2 });
    let pic = it.cover.as_deref().and_then(picture);
    let room = BUDGET - pic.as_ref().map_or(0.0, |p| p.len() as f64 * 4.0 / 3.0);
    let br = if it.secs > 1.0 { (room * 8.0 / it.secs as f64).clamp(MIN_BR, MAX_BR) } else { MAX_BR };
    let br = (br / 1000.0).floor() * 1000.0;
    unsafe {
        let mut err = 0;
        let enc = opus_encoder_create(48000, och as i32, OPUS_APPLICATION_AUDIO, &mut err);
        if enc.is_null() || err != 0 { return Err(format!("opus encoder: {err}")); }
        struct Free(*mut OpusEncoder);
        impl Drop for Free { fn drop(&mut self) { unsafe { opus_encoder_destroy(self.0) } } }
        let _free = Free(enc);
        opus_encoder_ctl(enc, OPUS_SET_BITRATE_REQUEST, br as i32);
        opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY_REQUEST, if br >= 160_000.0 { 5 } else { 8 }); // effort pays at low rates; at 192 kb/s 5 sounds the same, much sooner
        opus_encoder_ctl(enc, OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_MUSIC);
        if br < MAX_BR { opus_encoder_ctl(enc, OPUS_SET_VBR_CONSTRAINT_REQUEST, 1); } // held to its budget
        let mut pre: i32 = 0;
        opus_encoder_ctl(enc, OPUS_GET_LOOKAHEAD_REQUEST, &mut pre as *mut i32);
        let file = std::fs::File::create(out).map_err(|e| e.to_string())?;
        let serial = (it.src.to_string_lossy().bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32))) | 1;
        let mut ogg = Ogg { w: std::io::BufWriter::new(file), serial, seq: 0, segs: Vec::new(), body: Vec::new(), gran: 0, cont: false, first: true };
        let io = |e: std::io::Error| e.to_string();
        // the head: version, channels, pre-skip, the source's rate, no gain, mapping family 0
        let mut head = b"OpusHead\x01".to_vec();
        head.push(och as u8);
        head.extend((pre as u16).to_le_bytes());
        head.extend(f.rate.to_le_bytes());
        head.extend([0, 0, 0]);
        ogg.packet(&head, 0).map_err(io)?;
        ogg.flush(false).map_err(io)?;
        let mut tags = b"OpusTags".to_vec();
        let vendor = b"Grovr";
        tags.extend((vendor.len() as u32).to_le_bytes());
        tags.extend(vendor);
        let mut c: Vec<String> = [("TITLE", &it.title), ("ARTIST", &it.artist), ("ALBUM", &it.album)].iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={v}")).collect();
        if let Some(p) = &pic { c.push(format!("METADATA_BLOCK_PICTURE={}", base64(p))); }
        tags.extend((c.len() as u32).to_le_bytes());
        for s in &c { tags.extend((s.len() as u32).to_le_bytes()); tags.extend(s.as_bytes()); }
        ogg.packet(&tags, 0).map_err(io)?;
        ogg.flush(false).map_err(io)?;
        let mut rs = (f.rate != 48000).then(|| Rs::new(f.rate, och));
        let (mut chunk, mut mixed, mut pcm, mut pk) = (Vec::new(), Vec::new(), Vec::<f32>::new(), vec![0u8; 4000]);
        let (mut coded, mut real) = (0u64, 0u64); // 48 kHz frames handed to the encoder; of them, the song's own
        let frame = 960usize; // 20 ms
        let mut finished = false;
        let (mut t_rd, mut t_rs, mut t_enc) = (0f64, 0f64, 0f64);
        while !finished {
            chunk.clear();
            let t0 = std::time::Instant::now();
            let more = rd.read(&mut chunk);
            t_rd += t0.elapsed().as_secs_f64();
            let t0 = std::time::Instant::now();
            // to mono or stereo: more channels fold into two (centre and surrounds at -3 dB)
            mixed.clear();
            for fr in chunk.chunks_exact(ich) {
                match (ich, och) {
                    (1, _) => mixed.push(fr[0]),
                    (2, _) => mixed.extend_from_slice(fr),
                    _ => {
                        let c = fr.get(2).copied().unwrap_or(0.0) * 0.707;
                        let (sl, sr) = (fr.get(4).copied().unwrap_or(0.0) * 0.707, fr.get(5).copied().unwrap_or(0.0) * 0.707);
                        mixed.push((fr[0] + c + sl) * 0.6);
                        mixed.push((fr[1] + c + sr) * 0.6);
                    }
                }
            }
            match &mut rs {
                Some(r) => { r.push(&mixed); r.pull(&mut pcm, !more); }
                None => pcm.extend_from_slice(&mixed),
            }
            if !more {
                finished = true;
                real = coded + (pcm.len() / och) as u64;
                // the encoder's look-ahead flushed out, the last frame filled
                let want = real + pre as u64;
                let total = want.div_ceil(frame as u64) * frame as u64;
                pcm.resize((total - coded) as usize * och, 0.0);
            }
            t_rs += t0.elapsed().as_secs_f64();
            let t0 = std::time::Instant::now();
            let mut at = 0;
            while pcm.len() - at >= frame * och {
                let n = opus_encode_float(enc, pcm[at..].as_ptr(), frame as i32, pk.as_mut_ptr(), pk.len() as i32);
                if n < 0 { return Err(format!("opus encode: {n}")); }
                at += frame * och;
                coded += frame as u64;
                let gran = if finished && pcm.len() - at < frame * och { (real + pre as u64) as i64 } else { coded as i64 };
                ogg.packet(&pk[..n as usize], gran).map_err(io)?;
                if ogg.body.len() > 4000 { ogg.flush(false).map_err(io)?; }
            }
            pcm.drain(..at);
            t_enc += t0.elapsed().as_secs_f64();
        }
        if std::env::var("RT_SHARE").is_ok() { println!("decode {t_rd:.2} s, mix+resample {t_rs:.2} s, encode+write {t_enc:.2} s, {} kb/s", br / 1000.0); }
        ogg.flush(true).map_err(io)?;
        std::io::Write::flush(&mut ogg.w).map_err(io)?;
    }
    Ok(())
}

// ---------- which app a drop lands in

/// The program a window belongs to (its file name, lower case).
unsafe fn exe_of(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut b = [0u16; 1024];
    let mut n = b.len() as u32;
    let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n);
    let _ = CloseHandle(h);
    r.ok()?;
    Path::new(&String::from_utf16_lossy(&b[..n as usize])).file_name().map(|s| s.to_string_lossy().to_lowercase())
}
/// The program whose window is under the pointer (during a drag: where it would drop).
pub fn app_under_pointer() -> Option<String> {
    if let Ok(v) = std::env::var("RT_SHAREAPP") { return Some(v); } // testing: as if the pointer were over this program
    unsafe {
        let mut p = POINT::default();
        GetCursorPos(&mut p).ok()?;
        let w = WindowFromPoint(p);
        let mut pid = 0;
        GetWindowThreadProcessId(w, Some(&mut pid));
        exe_of(pid)
    }
}

/// What a program calls itself (its file description), else its file name without ".exe".
unsafe fn app_name(exe_path: &str) -> String {
    use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    let stem = Path::new(exe_path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let p = HSTRING::from(exe_path);
    let n = GetFileVersionInfoSizeW(&p, None);
    if n == 0 { return stem; }
    let mut buf = vec![0u8; n as usize];
    if GetFileVersionInfoW(&p, 0, n, buf.as_mut_ptr() as *mut _).is_err() { return stem; }
    let (mut tr, mut tl) = (std::ptr::null_mut(), 0u32);
    if !VerQueryValueW(buf.as_ptr() as *const _, w!("\\VarFileInfo\\Translation"), &mut tr, &mut tl).as_bool() || tl < 4 { return stem; }
    let (lang, cp) = (*(tr as *const u16), *(tr as *const u16).add(1));
    let key = HSTRING::from(format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\FileDescription"));
    let (mut d, mut dl) = (std::ptr::null_mut(), 0u32);
    if VerQueryValueW(buf.as_ptr() as *const _, &key, &mut d, &mut dl).as_bool() && dl > 1 {
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(d as *const u16, dl as usize - 1)).trim().to_string();
        if !s.is_empty() && s.len() <= 40 { return s; }
    }
    stem
}

/// The programs with a window open now (not Grovr, not ones in `skip`): file name and name, by name.
pub fn running(skip: &[String]) -> Vec<(String, String)> {
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe extern "system" fn each(w: HWND, l: LPARAM) -> BOOL {
        let v = &mut *(l.0 as *mut Vec<HWND>);
        v.push(w);
        TRUE
    }
    unsafe fn path_of(pid: u32) -> Option<String> {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut b = [0u16; 1024];
        let mut n = b.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n);
        let _ = CloseHandle(h);
        r.ok().map(|_| String::from_utf16_lossy(&b[..n as usize]))
    }
    let mut out: Vec<(String, String)> = Vec::new();
    unsafe {
        let me = std::process::id();
        let mut wins: Vec<HWND> = Vec::new();
        let _ = EnumWindows(Some(each), LPARAM(&mut wins as *mut _ as isize));
        for w in wins {
            if !IsWindowVisible(w).as_bool() || GetWindowTextLengthW(w) == 0 || GetWindow(w, GW_OWNER).is_ok_and(|o| !o.0.is_null()) { continue; }
            if GetWindowLongW(w, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 { continue; }
            let mut pid = 0;
            GetWindowThreadProcessId(w, Some(&mut pid));
            let Some(mut path) = path_of(pid) else { continue };
            // a Store app's window belongs to its frame host; the app is the child window's program
            if path.to_lowercase().ends_with("applicationframehost.exe") {
                let mut kids: Vec<HWND> = Vec::new();
                let _ = EnumChildWindows(w, Some(each), LPARAM(&mut kids as *mut _ as isize));
                let Some(p) = kids.into_iter().find_map(|k| { let mut q = 0; GetWindowThreadProcessId(k, Some(&mut q)); (q != pid).then(|| path_of(q)).flatten() }) else { continue };
                path = p;
            }
            if pid == me { continue; }
            let exe = Path::new(&path).file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
            if exe.is_empty() || skip.contains(&exe) || out.iter().any(|o| o.0 == exe) || matches!(exe.as_str(), "explorer.exe" | "textinputhost.exe" | "systemsettings.exe") { continue; }
            out.push((exe, app_name(&path)));
        }
    }
    out.sort_by_key(|o| o.1.to_lowercase());
    out
}

// ---------- the drag's data

/// The formats that say which files a drag carries (the rest — the drag's picture, its "Copy to" line — stay the
/// shell's).
fn file_format(cf: u16) -> bool {
    static F: std::sync::OnceLock<[u16; 3]> = std::sync::OnceLock::new();
    let f = F.get_or_init(|| unsafe { [w!("Shell IDList Array"), w!("FileName"), w!("FileNameW")].map(|n| windows::Win32::System::DataExchange::RegisterClipboardFormatW(n) as u16) });
    cf == 15 /* CF_HDROP */ || f.contains(&cf)
}

/// The drag's data: the shell's for the original files, except that an app on the list reading which files the drag
/// carries is given the converted ones (waiting for them if they aren't ready).
#[windows::core::implement(IDataObject)]
pub struct Data { orig: IDataObject, job: Arc<Job>, apps: Vec<String>, conv: std::cell::RefCell<Option<IDataObject>>, make: fn(&[PathBuf]) -> Option<IDataObject> }
impl Data {
    pub fn new(orig: IDataObject, job: Arc<Job>, apps: Vec<String>, make: fn(&[PathBuf]) -> Option<IDataObject>) -> IDataObject {
        Data { orig, job, apps, conv: Default::default(), make }.into()
    }
}
impl Data_Impl {
    fn src(&self, f: *const FORMATETC) -> IDataObject {
        let cf = unsafe { f.as_ref() }.map_or(0, |f| f.cfFormat);
        if !file_format(cf) || !app_under_pointer().is_some_and(|a| self.apps.contains(&a)) { return self.orig.clone(); }
        if self.conv.borrow().is_none() { *self.conv.borrow_mut() = (self.make)(&self.job.wait()); }
        self.conv.borrow().clone().unwrap_or_else(|| self.orig.clone())
    }
}
impl IDataObject_Impl for Data_Impl {
    fn GetData(&self, f: *const FORMATETC) -> windows::core::Result<STGMEDIUM> { unsafe { self.src(f).GetData(f) } }
    fn GetDataHere(&self, f: *const FORMATETC, m: *mut STGMEDIUM) -> windows::core::Result<()> { unsafe { self.src(f).GetDataHere(f, m) } }
    fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT { unsafe { self.orig.QueryGetData(f) } }
    fn GetCanonicalFormatEtc(&self, f: *const FORMATETC, o: *mut FORMATETC) -> HRESULT { unsafe { self.orig.GetCanonicalFormatEtc(f, o) } }
    fn SetData(&self, f: *const FORMATETC, m: *const STGMEDIUM, r: BOOL) -> windows::core::Result<()> { unsafe { self.orig.SetData(f, m, r) } }
    fn EnumFormatEtc(&self, d: u32) -> windows::core::Result<IEnumFORMATETC> { unsafe { self.orig.EnumFormatEtc(d) } }
    fn DAdvise(&self, f: *const FORMATETC, a: u32, s: Option<&IAdviseSink>) -> windows::core::Result<u32> { unsafe { self.orig.DAdvise(f, a, s) } }
    fn DUnadvise(&self, c: u32) -> windows::core::Result<()> { unsafe { self.orig.DUnadvise(c) } }
    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> { unsafe { self.orig.EnumDAdvise() } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_round_trip() {
        let v = vec![App { exe: "discord.exe".into(), name: "Discord".into(), on: true }, App { exe: "telegram.exe".into(), name: "Telegram Desktop".into(), on: false }];
        assert_eq!(load_apps(&save_apps(&v)), v);
        assert_eq!(load_apps(""), Vec::new());
    }

    #[test]
    fn b64() { assert_eq!(base64(b"Man"), "TWFu"); assert_eq!(base64(b"Ma"), "TWE="); assert_eq!(base64(b"M"), "TQ=="); }

    /// A 1 kHz tone at 44.1 kHz comes out at 48 kHz the same tone, the same length, no louder.
    #[test]
    fn resample_tone() {
        let n = 44100;
        let x: Vec<f32> = (0..n).map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 44100.0).sin() * 0.5).collect();
        let mut r = Rs::new(44100, 1);
        let mut out = Vec::new();
        for c in x.chunks(1000) { r.push(c); r.pull(&mut out, false); }
        r.pull(&mut out, true);
        assert_eq!(out.len(), 48000);
        let err = out.iter().enumerate().skip(100).take(47800).map(|(i, &y)| (y - (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48000.0).sin() * 0.5).abs()).fold(0.0, f32::max);
        assert!(err < 2e-3, "error {err}");
    }
}

#[cfg(test)]
mod live {
    /// The programs "Add app…" would offer right now (run by hand: cargo test share::live -- --ignored --nocapture).
    #[test]
    #[ignore]
    fn running_apps() { for (exe, name) in super::running(&[]) { println!("{name}  ({exe})"); } }
}
