//! "Find lyrics online…": a card for songs (chosen rows, or a whole album) that asks LRCLIB (free, no account) for
//! each one's lyrics, timed when it has them. A song matches by title and artist, and by length within 2 seconds, so
//! another cut of it isn't taken; when only another artist's version of the title is found (at the same length), it's
//! offered but not chosen, to be checked first. What's found is saved as a .lrc file beside each song (the song itself isn't touched);
//! a song that already has one keeps it unless its found lyrics are chosen for it, and then the one there is kept,
//! renamed "… (old).lrc". Only each song's title, artist, album and length go out.
use crate::*;
use json::J;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// Posted by the searching threads (lparam 0) and the saving (lparam 1).
pub const WM_LYRICS: u32 = 0x8000 + 17;
const ROW: f32 = 34.0;
/// Songs looked up side by side.
const THREADS: usize = 4;

/// What was found for a song.
#[derive(Clone, PartialEq, Debug)]
pub(crate) enum Got { Searching, Timed(String), Plain(String), Instrumental, NotFound, Failed, Other(String, Box<Got>) }
/// The lyrics found (another artist's included).
fn text(g: &Got) -> Option<&String> { match g { Got::Timed(t) | Got::Plain(t) => Some(t), Got::Other(_, g) => text(g), _ => None } }

pub(crate) struct Song { no: String, title: String, artist: String, album: String, secs: f32, file: PathBuf, sub: bool, has: bool }
pub(crate) struct LyricFind {
    /// save: whether each song's found lyrics are saved (set once, when they arrive; then the user's).
    songs: Vec<Song>, got: Arc<Mutex<Vec<Got>>>, save: Vec<bool>, decided: Vec<bool>, what: String,
    /// The song whose lyrics show on the right; the first row in view.
    pub sel: usize, pub first: usize,
    saving: bool, msg: String,
}

impl App {
    /// Opens the card for these songs and starts looking.
    pub(crate) fn lyr_open(&mut self, tracks: Vec<u64>, album: Option<u64>) {
        let songs: Vec<Song> = tracks.iter().take(2000).map(|&t| {
            let v = self.lib.tag_values(t);
            let row = self.lib.track(t);
            let (file, sub) = crate::dec::split_sub(&self.lib.path(t));
            let has = sub.is_none() && !scan::lrc(&file).is_empty();
            Song { no: v[5].clone(), title: row.title.clone(), artist: row.artist.clone(), album: v[2].clone(), secs: row.secs, file, sub: sub.is_some(), has }
        }).collect();
        if songs.is_empty() { return; }
        let n = songs.len();
        let what = match album { Some(a) if self.lib.album_tracks(a).len() == n => format!("{} \u{00b7} {n} song{}", self.lib.album(a).title, if n == 1 { "" } else { "s" }), _ => format!("{n} song{}", if n == 1 { "" } else { "s" }) };
        let got = Arc::new(Mutex::new(vec![Got::Searching; n]));
        let jobs: Arc<Vec<(String, String, String, f32)>> = Arc::new(songs.iter().map(|s| (s.title.clone(), s.artist.clone(), s.album.clone(), s.secs)).collect());
        let next = Arc::new(AtomicUsize::new(0));
        let hwnd = self.hwnd.0 as isize;
        for _ in 0..THREADS.min(n) {
            let (got, jobs, next) = (got.clone(), jobs.clone(), next.clone());
            let _ = std::thread::Builder::new().name("lyrics".into()).spawn(move || loop {
                let i = next.fetch_add(1, Relaxed);
                let Some((title, artist, album, secs)) = jobs.get(i) else { break };
                let g = lookup(title, artist, album, *secs);
                { let mut v = got.lock().unwrap(); if let Some(x) = v.get_mut(i) { *x = g; } }
                unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_LYRICS, WPARAM(0), LPARAM(0)); }
            });
        }
        self.lyr_find = Some(LyricFind { save: vec![false; n], decided: vec![false; n], songs, got, what, sel: 0, first: 0, saving: false, msg: String::new() });
        self.focus = false;
    }
    /// Testing: waits for every song to be looked up (up to 60 s) and prints what was found; with RT_LYRSAVE, saves.
    pub(crate) fn lyr_wait(&mut self) {
        for _ in 0..600 {
            if self.lyr_find.as_ref().map_or(true, |f| !f.got.lock().unwrap().contains(&Got::Searching)) { break; }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        self.lyr_news(0);
        let Some(f) = &self.lyr_find else { return };
        for (i, (s, g)) in f.songs.iter().zip(f.got.lock().unwrap().iter()).enumerate() {
            let what = match g { Got::Timed(t) => format!("timed, {} lines", t.lines().count()), Got::Plain(t) => format!("plain, {} lines", t.lines().count()), g => format!("{g:?}") };
            eprintln!("  {:>2} {:<40} {:>6.1}s has={} save={} {what}", s.no, s.title, s.secs, s.has, f.save[i]);
        }
        if std::env::var("RT_LYRSAVE").is_ok() { self.lyr_save(); }
    }
    pub(crate) fn lyr_close(&mut self) { if self.lyr_find.as_ref().is_some_and(|f| f.saving) { return; } self.lyr_find = None; }
    /// The threads' news: a song looked up (lparam 0) is saved unless it already has lyrics; the saving's end (1).
    pub(crate) fn lyr_news(&mut self, lp: isize) {
        let Some(f) = &mut self.lyr_find else { return };
        if lp == 0 {
            let g = f.got.lock().unwrap();
            for (i, s) in f.songs.iter().enumerate() {
                // newly found: saved unless the song has lyrics, or can't have a file of its own (a cue sheet's track)
                if !f.decided[i] && g[i] != Got::Searching { f.decided[i] = true; f.save[i] = matches!(g[i], Got::Timed(_) | Got::Plain(_)) && !s.has && !s.sub; }
            }
            return;
        }
        f.saving = false;
        let done = f.msg.is_empty();
        self.quiet_until = Some(Instant::now() + std::time::Duration::from_secs(12));
        self.start_scan();
        if done { self.lyr_find = None; }
    }
    /// Writes the chosen lyrics beside their songs (a .lrc there before kept as "… (old).lrc").
    fn lyr_save(&mut self) {
        let Some(f) = &mut self.lyr_find else { return };
        if f.saving { return; }
        let g = f.got.lock().unwrap().clone();
        let mut errs = Vec::new();
        let mut n = 0;
        for (i, s) in f.songs.iter().enumerate() {
            if !f.save[i] || s.sub { continue; }
            let Some(text) = text(&g[i]) else { continue };
            let out = s.file.with_extension("lrc");
            let r = (|| -> std::io::Result<()> {
                if out.exists() { std::fs::rename(&out, coverfind::old_name(&out))?; }
                std::fs::write(&out, text.replace("\r\n", "\n").trim_end().to_string() + "\n")
            })();
            match r { Ok(()) => n += 1, Err(x) => errs.push(format!("{}: {x}", out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())) }
        }
        if n == 0 && errs.is_empty() { self.lyr_find = None; return; }
        f.msg = if errs.is_empty() { String::new() } else { format!("{} couldn't be saved: {}", errs.len(), errs[0]) };
        f.saving = true;
        // the library learns them by a rescan, once the window has drawn this
        unsafe { let _ = PostMessageW(self.hwnd, WM_LYRICS, WPARAM(0), LPARAM(1)); }
    }
    pub(crate) fn lyr_key(&mut self, k: VIRTUAL_KEY) -> bool {
        let Some(f) = &mut self.lyr_find else { return false };
        let n = f.songs.len();
        match k {
            VK_ESCAPE => self.lyr_close(),
            VK_RETURN => self.lyr_save(),
            VK_DOWN => f.sel = (f.sel + 1).min(n - 1),
            VK_UP => f.sel = f.sel.saturating_sub(1),
            VK_SPACE => lyr_toggle(f, f.sel),
            _ => {}
        }
        true
    }
    pub(crate) fn lyr_click(&mut self, c: Click) {
        let Some(f) = &mut self.lyr_find else { return };
        if f.saving { return; }
        match c {
            Click::LyrRow(i) => { f.sel = i as usize; }
            Click::LyrTick(i) => lyr_toggle(f, i as usize),
            Click::LyrSave => self.lyr_save(),
            Click::LyrCancel => self.lyr_close(),
            _ => {}
        }
    }

    pub(crate) unsafe fn draw_lyr(&mut self, texts: &mut Vec<Text>) {
        let (l, t, r, b) = self.card_box(900.0, 640.0);
        let Some(f) = &self.lyr_find else { return };
        let (what, saving) = (f.what.clone(), f.saving);
        let g = f.got.lock().unwrap().clone();
        self.card_frame(texts, (l, t, r, b), "Find lyrics", &format!("{what} \u{00b7} from LRCLIB"), (!saving).then_some(Click::LyrCancel));
        // the songs on the left, the chosen one's lyrics on the right
        let (top, bottom) = (t + 80.0, b - 28.0 - 32.0 - 16.0);
        let split = l + ((r - l) * 0.58).round();
        let per = (((bottom - top) / ROW).floor() as usize).max(1);
        let Some(f) = &mut self.lyr_find else { return };
        let n = f.songs.len();
        f.first = f.first.min(n.saturating_sub(per));
        if f.sel < f.first { f.first = f.sel; } else if f.sel >= f.first + per { f.first = f.sel + 1 - per; }
        let (first, sel) = (f.first, f.sel);
        let rows: Vec<(String, String, String, bool, bool, bool)> = f.songs.iter().enumerate().skip(first).take(per).map(|(i, s)| (s.no.clone(), s.title.clone(), fmt_time(s.secs), f.save[i], s.has, s.sub)).collect();
        for (k, (no, title, len, save, has, sub)) in rows.into_iter().enumerate() {
            let i = first + k;
            let y = top + k as f32 * ROW;
            if i == sel { self.rrect(l + 16.0, y, split - 8.0, y + ROW - 2.0, 6.0, 0x262626, 255); }
            self.hit((l + 16.0, y, split - l - 24.0, ROW - 2.0), Click::LyrRow(i as u32));
            let can = text(&g[i]).is_some() && !sub;
            // the tick: whether this song's found lyrics are saved
            if can { self.card_tick(texts, l + 26.0, y + 5.0, "", save, Some(Click::LyrTick(i as u32))); }
            texts.push(Text { s: w16(&no), font: F_SMALL12, r: (l + 52.0, y, l + 76.0, y + ROW - 2.0), color: T3, right: false, spacing: false });
            let (st, col) = match (&g[i], has, sub) {
                (_, _, true) => ("A cue sheet's track", T3),
                (Got::Searching, _, _) => ("Searching\u{2026}", T3),
                (Got::Timed(_), true, _) if !save => ("Has lyrics \u{00b7} kept", T2),
                (Got::Plain(_), true, _) if !save => ("Has lyrics \u{00b7} kept", T2),
                (Got::Timed(_), _, _) => ("Timed", 0x9fd49f),
                (Got::Plain(_), _, _) => ("Plain text", 0xe0c48c),
                (Got::Instrumental, _, _) => ("Instrumental", T2),
                (Got::NotFound, true, _) => ("Has lyrics", T2),
                (Got::NotFound, _, _) => ("Not found", T3),
                (Got::Failed, _, _) => ("Couldn't reach LRCLIB", 0xd08a8a),
                (Got::Other(..), true, _) if !save => ("Has lyrics \u{00b7} kept", T2),
                (Got::Other(..), _, _) => ("Other artist \u{00b7} check", 0xe0c48c),
            };
            let sw = 150.0;
            texts.push(Text { s: w16(&title), font: F_BODY, r: (l + 80.0, y, split - 24.0 - sw - 56.0, y + ROW - 2.0), color: T1, right: false, spacing: false });
            texts.push(Text { s: w16(&len), font: F_SMALL12, r: (split - 24.0 - sw - 50.0, y, split - 24.0 - sw - 8.0, y + ROW - 2.0), color: T3, right: true, spacing: false });
            texts.push(Text { s: w16(st), font: F_SMALL12, r: (split - 16.0 - sw, y, split - 16.0, y + ROW - 2.0), color: col, right: false, spacing: false });
        }
        if n > per {
            // where the list is: a thin bar at its right edge
            let (h, y) = ((bottom - top) * per as f32 / n as f32, top + (bottom - top) * first as f32 / n as f32);
            self.rrect(split - 6.0, y, split - 3.0, y + h.max(16.0), 1.5, 0x4a4a4a, 255);
        }
        // the chosen song's lyrics
        self.rrect(split + 8.0, top, r - 28.0, bottom, 8.0, 0x171717, 255);
        let lines: Vec<String> = match &g[sel] {
            Got::Other(by, g) => std::iter::once(format!("{by}'s version (same title and length). Tick it if the words are right.")).chain(text(g).map(|t| t.lines().map(|ln| strip_time(ln).to_string()).filter(|ln| !ln.trim().is_empty()).collect::<Vec<_>>()).unwrap_or_default()).collect(),
            Got::Timed(t) | Got::Plain(t) => t.lines().map(|ln| strip_time(ln).to_string()).filter(|ln| !ln.trim().is_empty()).collect(),
            Got::Instrumental => vec!["LRCLIB marks this song as instrumental.".into()],
            Got::Searching => vec!["Searching\u{2026}".into()],
            Got::NotFound => vec!["Not found on LRCLIB.".into()],
            Got::Failed => vec!["Couldn't reach LRCLIB. Check the connection.".into()],
        };
        let lh = 21.0;
        for (k, ln) in lines.iter().take(((bottom - top - 32.0) / lh) as usize).enumerate() {
            let y = top + 16.0 + k as f32 * lh;
            texts.push(Text { s: w16(ln), font: F_BODY, r: (split + 24.0, y, r - 44.0, y + lh), color: T2, right: false, spacing: false });
        }
        // at the bottom: how many, Cancel and Save
        let Some(f) = &self.lyr_find else { return };
        let k = f.save.iter().zip(&f.songs).filter(|(s, so)| **s && !so.sub).count();
        let found = g.iter().filter(|x| text(x).is_some()).count();
        let busy = g.iter().filter(|x| **x == Got::Searching).count();
        let msg = if !f.msg.is_empty() { f.msg.clone() } else if busy > 0 { format!("Looking\u{2026} {found} found so far, {busy} to go") } else { format!("{found} of {n} found") };
        let by = b - 28.0 - 32.0;
        let save = if k == 0 { "Save".to_string() } else { format!("Save {k} lyrics") };
        let sx = r - 28.0 - self.button_w(&save, true);
        let cx = sx - 10.0 - self.button_w("Cancel", false);
        self.card_button(texts, sx, by, &save, true, k > 0 && !saving, Click::LyrSave);
        self.card_button(texts, cx, by, "Cancel", false, !saving, Click::LyrCancel);
        texts.push(Text { s: w16(&msg), font: F_SMALL12, r: (l + 28.0, by, cx - 16.0, by + 32.0), color: T2, right: false, spacing: false });
    }
}
fn lyr_toggle(f: &mut LyricFind, i: usize) {
    let can = f.got.lock().unwrap().get(i).is_some_and(|g| text(g).is_some());
    if can && !f.songs[i].sub { f.save[i] = !f.save[i]; }
}
/// A .lrc line without its [mm:ss.xx] stamps.
fn strip_time(ln: &str) -> &str {
    let mut s = ln.trim_start();
    while let Some(rest) = s.strip_prefix('[') { match rest.split_once(']') { Some((ts, after)) if ts.contains(':') && ts.chars().next().is_some_and(|c| c.is_ascii_digit()) => s = after, _ => break } }
    s.trim()
}

/// LRCLIB's lyrics for a song: the exact match first (title, artist, album and length); then a search by title and
/// artist, and by title and its first artist (a tag naming several), taking a result of the same title within 2 s of
/// the length, timed over plain over instrumental; last, the title alone: another artist's version at that length.
fn lookup(title: &str, artist: &str, album: &str, secs: f32) -> Got {
    let base = "https://lrclib.net/api";
    let exact = format!("{base}/get?track_name={}&artist_name={}&album_name={}&duration={}", net::enc(title), net::enc(artist), net::enc(album), secs.round() as u32);
    if let Some(j) = net::get(&exact, 2 << 20).and_then(|b| json::parse(&b)) { if let Some(g) = got_of(&j) { return g; } }
    let search = |q: String| -> Option<Vec<J>> { net::get(&format!("{base}/search?{q}"), 8 << 20).and_then(|b| json::parse(&b)).map(|j| if let J::Arr(v) = j { v } else { Vec::new() }) };
    let first = artist.split([';', ',', '&', '/']).next().unwrap_or("").split(" feat").next().unwrap_or("").trim().to_string();
    let mut reached = false;
    for a in [artist.to_string(), first].into_iter().filter(|a| !a.is_empty()) {
        let Some(v) = search(format!("track_name={}&artist_name={}", net::enc(title), net::enc(&a))) else { continue };
        reached = true;
        if let Some((g, _)) = pick(&v, title, secs) { return g; }
    }
    match search(format!("track_name={}", net::enc(title))) {
        Some(v) => pick(&v, title, secs).map_or(Got::NotFound, |(g, by)| Got::Other(by, Box::new(g))),
        None if reached => Got::NotFound,
        None => Got::Failed,
    }
}
fn got_of(r: &J) -> Option<Got> {
    let s = |k: &str| r.get(k).str().filter(|t| !t.trim().is_empty()).map(str::to_string);
    if let Some(t) = s("syncedLyrics") { return Some(Got::Timed(t)); }
    if let Some(t) = s("plainLyrics") { return Some(Got::Plain(t)); }
    (r.get("instrumental") == &J::Bool(true)).then_some(Got::Instrumental)
}
/// The best of LRCLIB's search results for this title and length, and whose version it is.
fn pick(results: &[J], title: &str, secs: f32) -> Option<(Got, String)> {
    let t = library::norm(title);
    results.iter().filter(|r| {
        let name = library::norm(r.get("trackName").str().unwrap_or(""));
        let d = match r.get("duration") { J::Num(d) => *d as f32, _ => -100.0 };
        !name.is_empty() && (name == t || name.contains(&t) || t.contains(&name)) && (secs <= 0.0 || (d - secs).abs() <= 2.0)
    }).filter_map(|r| Some((got_of(r)?, r.get("artistName").str().unwrap_or("").to_string()))).min_by_key(|g| match g.0 { Got::Timed(_) => 0, Got::Plain(_) => 1, _ => 2 })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn picks_the_same_song_timed_first() {
        let j = json::parse(br#"[{"trackName":"Alastor's Game","duration":250.0,"syncedLyrics":"[00:01.00]wrong cut"},
            {"trackName":"Alastor's Game","duration":188.5,"plainLyrics":"plain"},
            {"trackName":"Alastor's Game (Reprise)","duration":188.0,"syncedLyrics":"[00:01.00]timed"},
            {"trackName":"Other","duration":188.0,"syncedLyrics":"[00:01.00]no"}]"#).unwrap();
        // the reprise's name holds the title; the 250 s cut is too long
        assert_eq!(pick(j.arr(), "Alastor's Game", 188.0).map(|x| x.0), Some(Got::Timed("[00:01.00]timed".into())));
        assert_eq!(pick(&j.arr()[..2], "Alastor's Game", 188.0).map(|x| x.0), Some(Got::Plain("plain".into())));
        assert_eq!(pick(j.arr(), "Nothing like it", 188.0), None);
    }
    #[test]
    fn reads_plain_lyrics() {
        let d = std::env::temp_dir().join(format!("grovr_lrc_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let song = d.join("a.flac");
        std::fs::write(d.join("a.lrc"), "\u{feff}[ar:Someone]\n[Chorus]\nFirst line\n\nSecond line\n").unwrap();
        assert_eq!(scan::lrc(&song), vec![(-1.0, "[Chorus]".to_string()), (-1.0, "First line".to_string()), (-1.0, "Second line".to_string())]);
        std::fs::write(d.join("a.lrc"), "[ar:Someone]\n[00:01.50]Timed\nloose words\n").unwrap();
        assert_eq!(scan::lrc(&song), vec![(1.5, "Timed".to_string())]);
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn strips_stamps() {
        assert_eq!(strip_time("[00:12.34][01:00.00] Hello"), "Hello");
        assert_eq!(strip_time("[ar:Someone]"), "[ar:Someone]");
        assert_eq!(strip_time("Plain line"), "Plain line");
    }
}
