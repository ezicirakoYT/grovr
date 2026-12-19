//! "Find cover online…": a card for one album that searches iTunes, Deezer and MusicBrainz (through its Cover Art
//! Archive), none of which needs an account, and shows every cover found at its real size, the likeliest first. The one
//! picked is saved into the album's files, and also as the folder's cover.jpg when the folder has a picture of its
//! own (Grovr shows a folder's picture before the art in its files) or some files can't carry art. A picture it
//! replaces there is kept, renamed "… (old)", and the art the files had is kept in the library folder's
//! cover_backup. Only the text in the box goes out: the album artist and title to begin with. From one album the card
//! can walk on to the next that has no cover.
use crate::*;
use json::J;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// Posted by the search (lparam 0) and by the saving (lparam 1; wparam = files done, usize::MAX when all are).
pub const WM_COVERS: u32 = 0x8000 + 16;
const SOURCES: [&str; 3] = ["iTunes", "Deezer", "MusicBrainz"];
/// Results asked of each source, and the most the card shows (two rows of five, the current cover first).
const PER_SOURCE: usize = 8;
const SHOWN: usize = 9;
/// The side (px) of a result's thumbnail, made where it's downloaded.
const THUMB: u32 = 360;

/// A cover found: where, for which release, its size, the picture, and how well its names match the album's.
pub(crate) struct Cand { key: u64, src: &'static str, title: String, w: u32, h: u32, bytes: Arc<Vec<u8>>, thumb: ts::Pixmap, score: u8, look: [u8; 64] }
/// What the searching threads have found so far, for search number `gen`.
#[derive(Default)]
pub(crate) struct Found { gen: u64, cands: Vec<Cand>, busy: u8, failed: Vec<&'static str> }

pub(crate) struct CoverFind {
    album: u64, tracks: Vec<u64>, title: String, artist: String,
    query: Vec<u16>, caret: usize, all: bool, searched: Vec<u16>,
    found: Arc<Mutex<Found>>, gen: u64, sel: Option<u64>,
    /// Thumbnails at the tiles' size, made once per size.
    scaled: HashMap<(u64, u32), ts::Pixmap>,
    /// While saving: (files done, of how many); then what happened.
    saving: Option<(usize, usize)>, msg: String, errors: Arc<Mutex<Vec<String>>>, done: Arc<AtomicUsize>,
    /// Walking the albums without a cover (after one is saved the next opens); the ones done or passed this time.
    walk: bool, seen: HashSet<u64>,
}

impl App {
    /// Opens the card for an album and starts searching.
    pub(crate) fn find_open(&mut self, album: u64, walk: bool, seen: HashSet<u64>) {
        let a = self.lib.album(album);
        let tracks = self.lib.album_tracks(album);
        if tracks.is_empty() { self.find = None; return; }
        let artist = if a.artist.eq_ignore_ascii_case("various artists") { String::new() } else { a.artist.clone() };
        let q = w16(format!("{artist} {}", a.title).trim());
        self.find = Some(CoverFind {
            album, tracks, title: a.title.clone(), artist, caret: q.len(), all: true, query: q, searched: Vec::new(),
            found: Arc::default(), gen: 0, sel: None, scaled: HashMap::new(), saving: None, msg: String::new(), errors: Arc::default(), done: Arc::default(), walk, seen,
        });
        self.focus = false;
        self.find_search();
    }
    pub(crate) fn find_close(&mut self) { if self.find.as_ref().is_some_and(|f| f.saving.is_some()) { return; } self.find = None; }

    /// Searches the three sources for the box's text, each on a thread of its own (and its pictures fetched side by
    /// side); what they find is posted as it comes.
    fn find_search(&mut self) {
        let hwnd = self.hwnd.0 as isize;
        let Some(f) = &mut self.find else { return };
        let q = String::from_utf16_lossy(&f.query).trim().to_string();
        if q.is_empty() { return; }
        f.searched = f.query.clone();
        f.gen += 1;
        f.sel = None;
        f.scaled.clear();
        f.msg.clear();
        *f.found.lock().unwrap() = Found { gen: f.gen, busy: SOURCES.len() as u8, ..Default::default() };
        for k in 0..SOURCES.len() {
            let (found, q, gen, title) = (f.found.clone(), q.clone(), f.gen, f.title.clone());
            let _ = std::thread::Builder::new().name("covers".into()).spawn(move || source(k, &q, gen, &found, &title, hwnd));
        }
    }
    /// Testing: waits (up to 30 s) for the search to finish, then chooses the nth result.
    pub(crate) fn find_wait(&mut self, pick: Option<usize>) {
        let Some(f) = &mut self.find else { return };
        for _ in 0..300 { if f.found.lock().unwrap().busy == 0 { break; } std::thread::sleep(std::time::Duration::from_millis(100)); }
        let g = f.found.lock().unwrap();
        eprintln!("cover search: {} found, failed {:?}", g.cands.len(), g.failed);
        for c in &g.cands { eprintln!("  {:>4}x{:<4} {:<11} score {} {}", c.w, c.h, c.src, c.score, c.title); }
        f.sel = pick.and_then(|i| g.cands.get(i)).map(|c| c.key);
        drop(g);
        // RT_FINDUSE: saves it, and waits for the files
        if std::env::var("RT_FINDUSE").is_err() || f.sel.is_none() { return; }
        self.find_use();
        let Some(f) = &self.find else { return };
        let total = f.saving.map_or(0, |s| s.1);
        for _ in 0..600 { if f.done.load(Relaxed) >= total { break; } std::thread::sleep(std::time::Duration::from_millis(50)); }
        std::thread::sleep(std::time::Duration::from_millis(200));
        eprintln!("saved into {} files; {:?} {}", f.done.load(Relaxed), f.errors.lock().unwrap(), f.msg);
    }
    /// The threads' news: lparam 0 the search, 1 the saving.
    pub(crate) fn find_news(&mut self, wp: usize, lp: isize) {
        if lp == 0 { return; } // the search: just drawn again
        let Some(f) = &mut self.find else { return };
        let Some((_, total)) = f.saving else { return };
        if wp != usize::MAX { f.saving = Some((wp, total)); return; }
        f.saving = None;
        let errs = f.errors.lock().unwrap().clone();
        f.seen.insert(f.album);
        let (walk, seen, album) = (f.walk, f.seen.clone(), f.album);
        // the library learns the new cover (the folder watcher's news of these writes is let pass)
        self.quiet_until = Some(Instant::now() + std::time::Duration::from_secs(12));
        self.start_scan();
        if !errs.is_empty() {
            if let Some(f) = &mut self.find { f.msg = format!("{} of {} files couldn't be saved: {}", errs.len(), total, errs[0]); }
            return;
        }
        if walk { self.find_next_from(album, seen); } else { self.find = None; }
    }
    /// "Next album without a cover": this one passed over.
    fn find_next(&mut self) {
        let Some(f) = &mut self.find else { return };
        if f.saving.is_some() { return; }
        f.seen.insert(f.album);
        let (album, seen) = (f.album, f.seen.clone());
        self.find_next_from(album, seen);
    }
    fn find_next_from(&mut self, album: u64, seen: HashSet<u64>) {
        match self.lib.next_without_cover(album, &seen) {
            Some(a) => self.find_open(a, true, seen),
            None => if let Some(f) = &mut self.find { f.msg = "Every other album has a cover.".into(); f.walk = false; } else { self.find = None },
        }
    }

    /// Saves the chosen cover: into the files (on a thread; the window shows how far it is), and into the folder
    /// when it has to be (see the top).
    fn find_use(&mut self) {
        let hwnd = self.hwnd.0 as isize;
        let Some(f) = &self.find else { return };
        if f.saving.is_some() { return; }
        let Some(key) = f.sel else { return };
        let Some(bytes) = f.found.lock().unwrap().cands.iter().find(|c| c.key == key).map(|c| c.bytes.clone()) else { return };
        let mut files: Vec<PathBuf> = f.tracks.iter().map(|&t| crate::dec::split_sub(&self.lib.path(t)).0).collect();
        files.dedup();
        let (writable, other): (Vec<PathBuf>, Vec<PathBuf>) = files.iter().cloned().partition(|p| tagw::can_write(p));
        let ext = if bytes.starts_with(b"\x89PNG") { "png" } else { "jpg" };
        // the art the files had, kept
        if let Some(old) = writable.first().and_then(|p| scan::art(p)) {
            let dir = self.lib.dir.join("cover_backup");
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let oext = if old.starts_with(b"\x89PNG") { "png" } else { "jpg" };
            let _ = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(format!("{}-{now}.{oext}", f.album)), &old));
        }
        let dir = common_dir(&files);
        let mut msg = String::new();
        if let Some(dir) = &dir {
            if !other.is_empty() || scan::folder_pick(dir).is_some() {
                if let Err(x) = folder_cover(dir, &bytes, ext) { msg = format!("Couldn't save the folder's cover.{ext}: {x}"); }
            }
        }
        let Some(f) = &mut self.find else { return };
        f.msg = msg;
        let errors = f.errors.clone();
        errors.lock().unwrap().clear();
        f.saving = Some((0, writable.len()));
        let done = Arc::new(AtomicUsize::new(0));
        f.done = done.clone();
        let ed = tagw::Edit { cover: Some(Some(bytes.to_vec())), ..Default::default() };
        let _ = std::thread::Builder::new().name("cover-save".into()).spawn(move || {
            for p in &writable {
                if let Err(x) = tagw::write(p, &ed) { errors.lock().unwrap().push(format!("{}: {x}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())); }
                let n = done.fetch_add(1, Relaxed) + 1;
                unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_COVERS, WPARAM(n), LPARAM(1)); }
            }
            unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_COVERS, WPARAM(usize::MAX), LPARAM(1)); }
        });
    }

    /// A key while the card is open (it takes them all).
    pub(crate) fn find_key(&mut self, k: VIRTUAL_KEY, ctrl: bool) -> bool {
        let Some(f) = &mut self.find else { return false };
        if f.saving.is_some() { return true; }
        let n = f.query.len();
        match k {
            VK_ESCAPE => self.find_close(),
            // Enter: searches for new text; else uses the chosen cover
            VK_RETURN => { if f.query != f.searched { self.find_search(); } else { self.find_use(); } }
            VK_BACK => { if f.all { f.query.clear(); f.caret = 0; } else if f.caret > 0 { f.caret -= 1; f.query.remove(f.caret); } f.all = false; }
            VK_DELETE => { if f.all { f.query.clear(); f.caret = 0; } else if f.caret < n { f.query.remove(f.caret); } f.all = false; }
            VK_LEFT => { f.caret = if f.all { 0 } else { f.caret.saturating_sub(1) }; f.all = false; }
            VK_RIGHT => { f.caret = if f.all { n } else { (f.caret + 1).min(n) }; f.all = false; }
            VK_HOME => { f.caret = 0; f.all = false; }
            VK_END => { f.caret = n; f.all = false; }
            VK_A if ctrl => f.all = n > 0,
            VK_C if ctrl => { if f.all { unsafe { searchbox::clip_set(&f.query) } } }
            VK_X if ctrl => { if f.all { unsafe { searchbox::clip_set(&f.query) }; f.query.clear(); f.caret = 0; f.all = false; } }
            VK_V if ctrl => {
                if let Some(v) = unsafe { searchbox::clip_get() } {
                    let v: Vec<u16> = v.into_iter().map(|c| if c == 13 || c == 10 || c == 9 { 32 } else { c }).filter(|&c| c >= 32).collect();
                    if f.all { f.query.clear(); f.caret = 0; f.all = false; }
                    f.query.splice(f.caret..f.caret, v.iter().copied());
                    f.caret += v.len();
                }
            }
            _ => {}
        }
        true
    }
    pub(crate) fn find_char(&mut self, ch: u16) -> bool {
        let Some(f) = &mut self.find else { return false };
        if ch < 32 || ch == 127 || f.saving.is_some() { return true; }
        if f.all { f.query.clear(); f.caret = 0; f.all = false; }
        f.query.insert(f.caret, ch);
        f.caret += 1;
        true
    }
    pub(crate) fn find_click(&mut self, c: Click) {
        let Some(f) = &mut self.find else { return };
        if f.saving.is_some() { return; }
        match c {
            Click::CoverTile(i) => {
                let g = f.found.lock().unwrap();
                f.sel = g.cands.get(i as usize).map(|c| c.key);
            }
            Click::CoverSearch => self.find_search(),
            Click::CoverUse => self.find_use(),
            Click::CoverNext => self.find_next(),
            Click::CoverCancel => self.find_close(),
            _ => {}
        }
    }

    /// The card's box (l, t, r, b), and its grid: left, top, tile side, gap.
    fn find_geo(&self) -> ((f32, f32, f32, f32), (f32, f32, f32, f32)) {
        let (cw, ch) = ((self.w - 80.0).min(860.0), (self.h - 60.0).min(600.0));
        let (l, t) = (((self.w - cw) / 2.0).round(), ((self.h - ch) / 2.0).round());
        let (r, b) = (l + cw, t + ch);
        let (gap, cap) = (14.0, 38.0);
        let (gl, gt, gb) = (l + 28.0, t + 128.0, b - 28.0 - 32.0 - 20.0);
        let side = ((r - 28.0 - gl - 4.0 * gap) / 5.0).min((gb - gt - 2.0 * cap - gap) / 2.0).floor().max(40.0);
        ((l, t, r, b), (gl, gt, side, gap))
    }
    /// The card, over everything.
    pub(crate) unsafe fn draw_find(&mut self, texts: &mut Vec<Text>) {
        let ((l, t, r, b), (gl, gt, side, gap)) = self.find_geo();
        let s = self.s;
        let px = (side * s).round() as u32;
        // the results to show, their thumbnails made at the tiles' size first
        let (shown, busy, failed): (Vec<(u64, &'static str, String, u32, u32)>, bool, Vec<&'static str>) = {
            let Some(f) = &mut self.find else { return };
            let g = f.found.lock().unwrap();
            for c in g.cands.iter().take(SHOWN) {
                f.scaled.entry((c.key, px)).or_insert_with(|| {
                    let mut pm = ts::Pixmap::new(px.max(1), px.max(1)).unwrap();
                    let k = px as f32 / c.thumb.width() as f32;
                    let paint = ts::PixmapPaint { quality: ts::FilterQuality::Bicubic, ..Default::default() };
                    pm.draw_pixmap(0, 0, c.thumb.as_ref(), &paint, ts::Transform::from_scale(k, k), None);
                    pm
                });
            }
            (g.cands.iter().take(SHOWN).map(|c| (c.key, c.src, c.title.clone(), c.w, c.h)).collect(), g.busy > 0, g.failed.clone())
        };
        let Some(f) = &self.find else { return };
        let (album, n, saving, sel) = (f.album, f.tracks.len(), f.saving, f.sel);
        let sub = [f.title.as_str(), f.artist.as_str()].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join(" \u{00b7} ") + &format!(" \u{00b7} {n} track{}", if n == 1 { "" } else { "s" });
        let (query, caret, all) = (f.query.clone(), f.caret, f.all);
        // the page dimmed, and nothing under the card answers the pointer
        self.rrect(0.0, 0.0, self.w, self.h, 0.0, 0x000000, 150);
        self.hit((0.0, 0.0, self.w, self.h), Click::Block);
        for k in (1..=5).rev() { let e = k as f32 * 4.0; self.rrect(l - e * 0.5, t - e * 0.3 + 8.0, r + e * 0.5, b + e + 6.0, 12.0 + e, 0x000000, 30); }
        self.rrect(l, t, r, b, 12.0, 0x1c1c1c, 255);
        texts.push(Text { s: w16("Find a cover"), font: F_PANEL_TITLE, r: (l + 28.0, t + 20.0, r - 60.0, t + 46.0), color: T1, right: false, spacing: false });
        texts.push(Text { s: w16(&sub), font: F_SMALL12, r: (l + 28.0, t + 46.0, r - 60.0, t + 64.0), color: T3, right: false, spacing: false });
        self.icon(&self.ic.close16, r - 40.0, t + 22.0, 16.0, T2);
        if saving.is_none() { self.hit((r - 48.0, t + 14.0, 32.0, 32.0), Click::CoverCancel); }
        // the search box (it has the keys) and its button
        let (fy, bw) = (t + 80.0, self.text_w(&w16("Search"), F_BODY) + 36.0);
        let (fl, fr) = (l + 28.0, r - 28.0 - bw - 10.0);
        self.rrect(fl, fy, fr, fy + 32.0, 5.0, 0x2a2a2a, 255);
        self.rrect(fl, fy + 31.0, fr, fy + 32.0, 0.0, 0x6a6a6a, 255);
        self.icon(&self.ic.search, fl + 10.0, fy + 9.0, 14.0, T3);
        let tx = fl + 32.0;
        if all && !query.is_empty() { let w = self.text_w(&query, F_BODY); self.rect(tx - 1.0, fy + 8.0, (tx + w + 1.0).min(fr - 6.0), fy + 24.0, 0x3d4a5c); }
        texts.push(Text { s: query.clone(), font: F_BODY, r: (tx, fy, fr - 8.0, fy + 32.0), color: T1, right: false, spacing: false });
        if !all { let cx = (tx + self.text_w(&query[..caret.min(query.len())], F_BODY)).min(fr - 7.0); self.rect(cx, fy + 8.0, cx + 1.0, fy + 24.0, T1); }
        self.rrect(fr + 10.0, fy, r - 28.0, fy + 32.0, 5.0, 0x262626, 255);
        texts.push(Text { s: w16("Search"), font: F_BODY, r: (fr + 10.0, fy, r - 28.0, fy + 32.0), color: T1, right: false, spacing: false }.centered(self.text_w(&w16("Search"), F_BODY)));
        if saving.is_none() { self.hit((fr + 10.0, fy, bw, 32.0), Click::CoverSearch); }
        // the grid: the current cover, then what was found (best first), then where more is still coming
        let tile = |i: usize| (gl + (i % 5) as f32 * (side + gap), gt + (i / 5) as f32 * (side + 38.0 + gap));
        let (x, y) = tile(0);
        if self.lib.album(album).cover.is_some() { self.small_cover(album, x, y, side); } else {
            self.rrect(x, y, x + side, y + side, 4.0, 0x262626, 255);
            texts.push(Text { s: w16("No cover"), font: F_BODY, r: (x, y, x + side, y + side), color: T3, right: false, spacing: false }.centered(self.text_w(&w16("No cover"), F_BODY)));
        }
        texts.push(Text { s: w16("Current cover"), font: F_SMALL12, r: (x, y + side + 6.0, x + side, y + side + 22.0), color: T2, right: false, spacing: false });
        for (i, (key, src, title, w, h)) in shown.iter().enumerate() {
            let (x, y) = tile(i + 1);
            if sel == Some(*key) { self.rrect(x - 3.0, y - 3.0, x + side + 3.0, y + side + 3.0, 6.0, 0xdedede, 255); self.rrect(x - 1.0, y - 1.0, x + side + 1.0, y + side + 1.0, 5.0, 0x1c1c1c, 255); }
            if let Some(pm) = self.find.as_ref().and_then(|f| f.scaled.get(&(*key, px))) { self.draw_pix(pm, x, y); }
            let size = if w == h { format!("{w} px \u{00b7} {src}") } else { format!("{w} \u{00d7} {h} \u{00b7} {src}") };
            texts.push(Text { s: w16(&size), font: F_SMALL12, r: (x, y + side + 6.0, x + side, y + side + 22.0), color: if sel == Some(*key) { T1 } else { T2 }, right: false, spacing: false });
            texts.push(Text { s: w16(title), font: F_SMALL12, r: (x, y + side + 22.0, x + side, y + side + 38.0), color: T3, right: false, spacing: false });
            if saving.is_none() { self.hit((x, y, side, side + 38.0), Click::CoverTile(i as u8)); }
        }
        if busy && shown.len() < SHOWN {
            for i in shown.len()..SHOWN {
                let (x, y) = tile(i + 1);
                self.rrect(x, y, x + side, y + side, 4.0, 0x222222, 255);
            }
            let (x, y) = tile(shown.len() + 1);
            texts.push(Text { s: w16("Searching\u{2026}"), font: F_SMALL12, r: (x, y, x + side, y + side), color: T3, right: false, spacing: false }.centered(self.text_w(&w16("Searching\u{2026}"), F_SMALL12)));
        } else if shown.is_empty() {
            let (x, y) = tile(1);
            let why = if failed.len() == SOURCES.len() { "Couldn't reach iTunes, Deezer or MusicBrainz. Check the connection and search again." } else { "No covers found. Try fewer words, or just the album's name." };
            texts.push(Text { s: w16(why), font: F_BODY, r: (x, y, r - 28.0, y + side), color: T2, right: false, spacing: false });
        }
        // at the bottom: the next album without a cover, how it's going, Cancel and Use this cover
        let by = b - 28.0 - 32.0;
        let use_w = self.text_w(&w16("Use this cover"), F_SEMI) + 40.0;
        let cancel_w = self.text_w(&w16("Cancel"), F_BODY) + 36.0;
        let next_w = self.text_w(&w16("Next without a cover"), F_BODY) + 36.0;
        let ux = r - 28.0 - use_w;
        let cx = ux - 10.0 - cancel_w;
        let ready = sel.is_some() && saving.is_none();
        self.rrect(ux, by, ux + use_w, by + 32.0, 6.0, if ready { 0xdedede } else { 0x3a3a3a }, 255);
        texts.push(Text { s: w16("Use this cover"), font: F_SEMI, r: (ux, by, ux + use_w, by + 32.0), color: if ready { 0x141414 } else { 0x8a8a8a }, right: false, spacing: false }.centered(self.text_w(&w16("Use this cover"), F_SEMI)));
        self.rrect(cx, by, cx + cancel_w, by + 32.0, 6.0, 0x262626, 255);
        texts.push(Text { s: w16("Cancel"), font: F_BODY, r: (cx, by, cx + cancel_w, by + 32.0), color: if saving.is_none() { T1 } else { T3 }, right: false, spacing: false }.centered(self.text_w(&w16("Cancel"), F_BODY)));
        self.rrect(l + 28.0, by, l + 28.0 + next_w, by + 32.0, 6.0, 0x262626, 255);
        texts.push(Text { s: w16("Next without a cover"), font: F_BODY, r: (l + 28.0, by, l + 28.0 + next_w, by + 32.0), color: if saving.is_none() { T1 } else { T3 }, right: false, spacing: false }.centered(self.text_w(&w16("Next without a cover"), F_BODY)));
        if saving.is_none() {
            if ready { self.hit((ux, by, use_w, 32.0), Click::CoverUse); }
            self.hit((cx, by, cancel_w, 32.0), Click::CoverCancel);
            self.hit((l + 28.0, by, next_w, 32.0), Click::CoverNext);
        }
        let msg = match (saving, &self.find) {
            (Some((d, tt)), _) => format!("Saving into {d} of {tt} files\u{2026}"),
            (None, Some(f)) if !f.msg.is_empty() => f.msg.clone(),
            _ if !failed.is_empty() && !shown.is_empty() => format!("Couldn't reach {}.", failed.join(" or ")),
            _ => String::new(),
        };
        if !msg.is_empty() { texts.push(Text { s: w16(&msg), font: F_SMALL12, r: (l + 28.0 + next_w + 16.0, by, cx - 16.0, by + 32.0), color: T2, right: false, spacing: false }); }
    }
    /// A picture at its own size at (x, y) DIPs, its corners rounded.
    pub(crate) unsafe fn draw_pix(&self, pm: &ts::Pixmap, x: f32, y: f32) {
        let s = self.s;
        let (l, t) = ((x * s).round(), (y * s).round());
        if let Some(path) = searchbox::rounded(l, t, pm.width() as f32, (4.0 * s).round()) {
            let mut p = ts::Paint::default();
            p.shader = ts::Pattern::new(pm.as_ref(), ts::SpreadMode::Pad, ts::FilterQuality::Nearest, 1.0, ts::Transform::from_translate(l, t));
            p.anti_alias = true;
            self.pm().fill_path(&path, &p, ts::FillRule::Winding, ts::Transform::identity(), None);
        }
    }
}

/// One source's search, then its pictures, fetched side by side; each is added as it arrives (unless a newer search
/// has begun), the window told.
fn source(k: usize, q: &str, gen: u64, found: &Mutex<Found>, title: &str, hwnd: isize) {
    let post = || unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_COVERS, WPARAM(0), LPARAM(0)); };
    let hits = match k { 0 => itunes(q), 1 => deezer(q), _ => musicbrainz(q) };
    match hits {
        None => { let mut f = found.lock().unwrap(); if f.gen == gen { f.failed.push(SOURCES[k]); } }
        Some(hits) => std::thread::scope(|sc| {
            for (name, url) in &hits {
                sc.spawn(move || {
                    if found.lock().unwrap().gen != gen { return; }
                    let Some(c) = net::get(url, 24 << 20).and_then(|b| cand(SOURCES[k], name, b, title)) else { return };
                    let mut f = found.lock().unwrap();
                    if f.gen != gen { return; }
                    // the same picture from another release (or another size of it): the largest is kept, with the
                    // better-matching release's name
                    match f.cands.iter().position(|x| x.key == c.key || alike(&x.look, &c.look)) {
                        Some(i) if c.w as u64 * c.h as u64 > f.cands[i].w as u64 * f.cands[i].h as u64 => { let score = c.score.max(f.cands[i].score); f.cands[i] = Cand { score, ..c }; }
                        Some(i) => { f.cands[i].score = f.cands[i].score.max(c.score); return; }
                        None => f.cands.push(c),
                    }
                    f.cands.sort_by(|a, b| b.score.cmp(&a.score).then((b.w as u64 * b.h as u64).cmp(&(a.w as u64 * a.h as u64))));
                    drop(f);
                    post();
                });
            }
        }),
    }
    { let mut f = found.lock().unwrap(); if f.gen == gen { f.busy = f.busy.saturating_sub(1); } }
    post();
}

/// (release name, picture address) from each source, or None when it couldn't be asked.
fn itunes(q: &str) -> Option<Vec<(String, String)>> {
    let j = json::parse(&net::get(&format!("https://itunes.apple.com/search?term={}&media=music&entity=album&limit={PER_SOURCE}", net::enc(q)), 4 << 20)?)?;
    // the artwork address asks for a size; 3000 gets the original, up to that
    Some(j.get("results").arr().iter().filter_map(|r| Some((r.get("collectionName").str()?.to_string(), r.get("artworkUrl100").str()?.replace("100x100bb", "3000x3000bb")))).collect())
}
fn deezer(q: &str) -> Option<Vec<(String, String)>> {
    let j = json::parse(&net::get(&format!("https://api.deezer.com/search/album?q={}&limit={PER_SOURCE}", net::enc(q)), 4 << 20)?)?;
    if j.get("data") == &J::Null { return None; } // an error answer
    // cover_xl is 1000 px; asking for 1800 gets the original, up to that
    Some(j.get("data").arr().iter().filter_map(|r| Some((r.get("title").str()?.to_string(), r.get("cover_xl").str()?.replace("/1000x1000-", "/1800x1800-")))).collect())
}
fn musicbrainz(q: &str) -> Option<Vec<(String, String)>> {
    // the words as plain text (Lucene's own characters escaped)
    let q: String = q.chars().flat_map(|c| { let e = "+-&|!(){}[]^\"~*?:\\/".contains(c); e.then_some('\\').into_iter().chain(std::iter::once(c)) }).collect();
    let url = format!("https://musicbrainz.org/ws/2/release/?query={}&fmt=json&limit={PER_SOURCE}", net::enc(&q));
    // it answers a client at most about once a second, and turns others away as busy: asked again a little later
    let j = (0..4).find_map(|k| {
        if k > 0 { std::thread::sleep(std::time::Duration::from_millis(1100 * k)); }
        net::get(&url, 4 << 20).and_then(|b| json::parse(&b)).filter(|j| j.get("releases") != &J::Null)
    })?;
    Some(j.get("releases").arr().iter().filter_map(|r| Some((r.get("title").str()?.to_string(), format!("https://coverartarchive.org/release/{}/front", r.get("id").str()?)))).collect())
}

/// A downloaded picture as a result: its size, a thumbnail, how well its release's name matches the album.
fn cand(src: &'static str, name: &str, bytes: Vec<u8>, title: &str) -> Option<Cand> {
    if !(bytes.starts_with(&[0xff, 0xd8]) || bytes.starts_with(b"\x89PNG")) { return None; } // what every tag format holds
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = wic.CreateStream().ok()?;
        stream.InitializeFromMemory(&bytes).ok()?;
        let frame = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?.GetFrame(0).ok()?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w < 50 || h < 50 { return None; }
        let thumb = decode_fill(&wic, &bytes, THUMB, THUMB, 0.5)?;
        let key = bytes.iter().fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3));
        // its look: the thumbnail's brightness in 8 × 8 blocks
        let mut look = [0u8; 64];
        let (d, bs) = (thumb.data(), THUMB as usize / 8);
        for (k, v) in look.iter_mut().enumerate() {
            let (bx, by) = (k % 8 * bs, k / 8 * bs);
            let sum: u32 = (by..by + bs).flat_map(|y| (bx..bx + bs).map(move |x| (y, x))).map(|(y, x)| { let i = (y * THUMB as usize + x) * 4; (d[i] as u32 * 29 + d[i + 1] as u32 * 150 + d[i + 2] as u32 * 77) >> 8 }).sum();
            *v = (sum / (bs * bs) as u32) as u8;
        }
        // the release named as the album first, then one whose name holds it (or is held in it)
        let (n, t) = (library::norm(name), library::norm(title));
        let score = if !t.is_empty() && n == t { 2 } else if !t.is_empty() && !n.is_empty() && (n.contains(&t) || t.contains(&n)) { 1 } else { 0 };
        Some(Cand { key, src, title: name.to_string(), w, h, bytes: Arc::new(bytes), thumb, score, look })
    }
}

/// Two looks that are the same picture: on average within 6 of 255 a block.
fn alike(a: &[u8; 64], b: &[u8; 64]) -> bool { a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u32).sum::<u32>() <= 6 * 64 }

/// The folder the album's files share.
fn common_dir(files: &[PathBuf]) -> Option<PathBuf> {
    let mut dir = files.first()?.parent()?.to_path_buf();
    for f in files { while !f.starts_with(&dir) { dir = dir.parent()?.to_path_buf(); } }
    Some(dir)
}
/// The cover as the folder's cover.jpg (or .png), made the picture a scan picks for it: a picture there that would be
/// picked first is kept, renamed "… (old)".
fn folder_cover(dir: &Path, bytes: &[u8], ext: &str) -> std::io::Result<()> {
    let new = dir.join(format!("cover.{ext}"));
    // one there by that name (in any case) is kept under its own name, "(old)" added
    let name = new.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if let Some(cur) = std::fs::read_dir(dir)?.flatten().map(|e| e.path()).find(|p| p.is_file() && p.file_name().map_or(false, |n| n.to_string_lossy().to_lowercase() == name)) { std::fs::rename(&cur, old_name(&cur))?; }
    std::fs::write(&new, bytes)?;
    let named = |p: &Path| p.file_stem().map_or(false, |s| matches!(s.to_string_lossy().to_lowercase().as_str(), "cover" | "folder" | "front"));
    for _ in 0..8 {
        match scan::folder_pick(dir) {
            Some(p) if p.to_string_lossy().to_lowercase() == new.to_string_lossy().to_lowercase() => return Ok(()),
            Some(p) if named(&p) => std::fs::rename(&p, old_name(&p))?,
            _ => return Ok(()),
        }
    }
    Ok(())
}
/// "cover (old).jpg", or "cover (old 2).jpg" … when that's taken.
fn old_name(p: &Path) -> PathBuf {
    let (stem, ext) = (p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(), p.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
    (1..).map(|k| p.with_file_name(if k == 1 { format!("{stem} (old).{ext}") } else { format!("{stem} (old {k}).{ext}") })).find(|q| !q.exists()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folder_cover_keeps_the_old_picture() {
        let d = std::env::temp_dir().join(format!("grovr_fc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Scans")).unwrap();
        std::fs::write(d.join("Cover.jpg"), b"old").unwrap();
        std::fs::write(d.join("Scans").join("folder.jpg"), b"scan").unwrap();
        std::fs::write(d.join("Scans").join("back.jpg"), b"back").unwrap();
        folder_cover(&d, b"new", "jpg").unwrap();
        assert_eq!(std::fs::read(d.join("cover.jpg")).unwrap(), b"new");
        assert_eq!(std::fs::read(d.join("Cover (old).jpg")).unwrap(), b"old");
        assert_eq!(scan::folder_pick(&d).unwrap().file_name().unwrap().to_string_lossy().to_lowercase(), "cover.jpg");
        // again: the one saved before is kept too
        folder_cover(&d, b"newer", "jpg").unwrap();
        assert_eq!(std::fs::read(d.join("cover.jpg")).unwrap(), b"newer");
        assert_eq!(std::fs::read(d.join("cover (old 2).jpg")).unwrap(), b"new");
        let names: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(names.contains(&"Cover (old).jpg".to_string()), "{names:?}"); // its own name kept, case and all
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn common_dir_of_discs() {
        let f = [PathBuf::from(r"D:\M\Album\CD1\01.flac"), PathBuf::from(r"D:\M\Album\CD2\01.flac")];
        assert_eq!(common_dir(&f), Some(PathBuf::from(r"D:\M\Album")));
    }
}
