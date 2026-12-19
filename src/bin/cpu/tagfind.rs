//! "Find tags online…": a card for one album that searches MusicBrainz, iTunes and Deezer (no accounts) for its
//! release, loads the one chosen with its track list, matches the album's songs to it (track number and length, then
//! title, then length alone; a song that matches nothing is left alone), and shows only what would change. Which kinds
//! of tag change can be chosen (artists are off to begin with: the library spells them its own way). Applying writes
//! the files on a thread, the values before kept in tag_backup.jsonl like the tag editor's. Only the text in the box
//! goes out, and the chosen release's number.
use crate::*;
use json::J;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// Posted by the search (lparam 0), a release's tracks arriving (2), and the saving (1; wparam files done, MAX at the end).
pub const WM_TAGFIND: u32 = 0x8000 + 18;
const SOURCES: [&str; 3] = ["MusicBrainz", "iTunes", "Deezer"];
const FIELDS: [&str; 6] = ["Titles", "Artists", "Album", "Year", "Genre", "Track numbers"];
const ROW: f32 = 28.0;

/// A release found: where, its number there, its names, year and how many tracks; how well it fits the album.
#[derive(Clone, Debug)]
pub(crate) struct Rel { src: &'static str, id: String, title: String, artist: String, year: String, n: u32, score: i32 }
#[derive(Clone, Debug, Default)]
pub(crate) struct RTrack { disc: u32, no: u32, title: String, artist: String, secs: f32 }
/// A release with its tracks.
#[derive(Clone, Debug, Default)]
pub(crate) struct Detail { title: String, artist: String, year: String, genre: String, tracks: Vec<RTrack> }
#[derive(Default)]
pub(crate) struct Search { gen: u64, rels: Vec<Rel>, busy: u8, failed: Vec<&'static str> }
/// One of the album's songs: its tags now ([title, artist, album, album artist, year, track, disc, genre]) and length.
#[derive(Clone)]
pub(crate) struct Local { id: u64, vals: [String; 8], secs: f32 }
/// A change: the song (an index into the album's), the tag (an index into Local::vals), before, after.
type Change = (usize, usize, String, String);

pub(crate) struct TagFind {
    album: u64, locals: Vec<Local>, query: card::Line, searched: Vec<u16>,
    search: Arc<Mutex<Search>>, gen: u64,
    /// The release chosen (its source and number), whether Grovr chose it (it follows the best until one is clicked),
    /// and its tracks once loaded (None inside: they couldn't be).
    sel: Option<(&'static str, String)>, auto: bool, detail: Arc<Mutex<Option<((&'static str, String), Option<Detail>)>>>,
    fields: [bool; 6], pub first: usize,
    saving: Option<(usize, usize)>, done: Arc<AtomicUsize>, errors: Arc<Mutex<Vec<String>>>, msg: String,
}

impl App {
    pub(crate) fn tagf_open(&mut self, album: u64) {
        let ids: Vec<u64> = self.lib.album_tracks(album).into_iter().filter(|&t| tagw::can_write(&self.lib.path(t))).collect();
        if ids.is_empty() { return; }
        let locals = ids.iter().map(|&t| Local { id: t, vals: self.lib.tag_values(t), secs: self.lib.track(t).secs }).collect();
        let a = self.lib.album(album);
        let artist = if a.artist.eq_ignore_ascii_case("various artists") { String::new() } else { a.artist.clone() };
        self.tag_find = Some(TagFind {
            album, locals, query: card::Line::new(format!("{artist} {}", a.title).trim()), searched: Vec::new(), search: Arc::default(), gen: 0,
            sel: None, auto: true, detail: Arc::default(), fields: [true, false, true, true, true, true], first: 0,
            saving: None, done: Arc::default(), errors: Arc::default(), msg: String::new(),
        });
        self.focus = false;
        self.tagf_search();
    }
    /// Testing: waits for the search and the chosen release's tracks (up to 40 s), prints them and the changes; with
    /// RT_TAGFAPPLY, applies them and waits for the files.
    pub(crate) fn tagf_wait(&mut self) {
        for _ in 0..400 {
            if let Some(f) = &self.tag_find { if f.search.lock().unwrap().busy == 0 && self.tagf_plan().is_some() { break; } }
            std::thread::sleep(std::time::Duration::from_millis(100));
            self.tagf_news(0, 0);
        }
        let Some(f) = &self.tag_find else { return };
        for r in f.search.lock().unwrap().rels.iter() { eprintln!("  {:>3} {:<11} {} | {} | {} | {} tracks", r.score, r.src, r.title, r.artist, r.year, r.n); }
        eprintln!("chosen {:?}", f.sel);
        let Some((ch, unmatched, n)) = self.tagf_plan() else { eprintln!("no plan"); return };
        eprintln!("{} changes, {unmatched} unmatched, release has {n} tracks", ch.len());
        for (song, old, new) in display(&self.tag_find.as_ref().unwrap().locals, &ch) { eprintln!("  {song}: {old} -> {new}"); }
        if std::env::var("RT_TAGFAPPLY").is_err() { return; }
        self.tagf_apply();
        let Some(f) = &self.tag_find else { return };
        let total = f.saving.map_or(0, |s| s.1);
        for _ in 0..600 { if f.done.load(Relaxed) >= total { break; } std::thread::sleep(std::time::Duration::from_millis(50)); }
        std::thread::sleep(std::time::Duration::from_millis(200));
        eprintln!("applied to {} files; {:?}", f.done.load(Relaxed), f.errors.lock().unwrap());
    }
    pub(crate) fn tagf_close(&mut self) { if self.tag_find.as_ref().is_some_and(|f| f.saving.is_some()) { return; } self.tag_find = None; }

    fn tagf_search(&mut self) {
        let hwnd = self.hwnd.0 as isize;
        let (title, n) = (self.tag_find.as_ref().map(|f| self.lib.album(f.album).title.clone()).unwrap_or_default(), self.tag_find.as_ref().map_or(0, |f| f.locals.len()));
        let Some(f) = &mut self.tag_find else { return };
        let q = f.query.string();
        if q.is_empty() { return; }
        f.searched = f.query.text.clone();
        f.gen += 1;
        f.sel = None;
        f.auto = true;
        f.first = 0;
        *f.search.lock().unwrap() = Search { gen: f.gen, busy: SOURCES.len() as u8, ..Default::default() };
        for k in 0..SOURCES.len() {
            let (search, q, gen, title) = (f.search.clone(), q.clone(), f.gen, title.clone());
            let _ = std::thread::Builder::new().name("tags".into()).spawn(move || {
                let found = match k { 0 => mb_search(&q), 1 => itunes_search(&q), _ => deezer_search(&q) };
                let mut s = search.lock().unwrap();
                if s.gen != gen { return; }
                match found {
                    // editions that look alike (the same name, year and track count from one source) show once
                    Some(v) => for mut r in v {
                        r.score = fit(&r, &title, n);
                        if !s.rels.iter().any(|x| x.src == r.src && x.year == r.year && x.n == r.n && library::norm(&x.title) == library::norm(&r.title)) { s.rels.push(r); }
                    },
                    None => s.failed.push(SOURCES[k]),
                }
                s.rels.sort_by(|a, b| b.score.cmp(&a.score));
                s.busy = s.busy.saturating_sub(1);
                drop(s);
                unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_TAGFIND, WPARAM(0), LPARAM(0)); }
            });
        }
    }
    /// Loads a release's tracks (on a thread; posted when they're in).
    fn tagf_choose(&mut self, key: (&'static str, String)) {
        let hwnd = self.hwnd.0 as isize;
        let Some(f) = &mut self.tag_find else { return };
        if f.sel.as_ref() == Some(&key) { return; }
        f.sel = Some(key.clone());
        f.first = 0;
        let detail = f.detail.clone();
        let _ = std::thread::Builder::new().name("tags".into()).spawn(move || {
            let d = match key.0 { "MusicBrainz" => mb_detail(&key.1), "iTunes" => itunes_detail(&key.1), _ => deezer_detail(&key.1) };
            *detail.lock().unwrap() = Some((key, d));
            unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_TAGFIND, WPARAM(0), LPARAM(2)); }
        });
    }
    /// The threads' news.
    pub(crate) fn tagf_news(&mut self, wp: usize, lp: isize) {
        let Some(f) = &mut self.tag_find else { return };
        if lp == 0 {
            // until one is clicked, the best so far is the one chosen
            let best = f.search.lock().unwrap().rels.first().map(|r| (r.src, r.id.clone()));
            if f.auto { if let Some(b) = best { self.tagf_choose(b); } }
            return;
        }
        if lp == 2 { return; }
        let Some((_, total)) = f.saving else { return };
        if wp != usize::MAX { f.saving = Some((wp, total)); return; }
        f.saving = None;
        let errs = f.errors.lock().unwrap().clone();
        self.quiet_until = Some(Instant::now() + std::time::Duration::from_secs(12));
        self.start_scan();
        if errs.is_empty() { self.tag_find = None; } else if let Some(f) = &mut self.tag_find { f.msg = format!("{} of {total} files couldn't be saved: {}", errs.len(), errs[0]); }
    }
    /// The changes the chosen release makes, with the kinds chosen; and how many songs matched nothing.
    fn tagf_plan(&self) -> Option<(Vec<Change>, usize, usize)> {
        let f = self.tag_find.as_ref()?;
        let d = f.detail.lock().unwrap();
        let (key, d) = d.as_ref()?;
        if f.sel.as_ref() != Some(key) { return None; }
        let d = d.as_ref()?;
        let m = matches(&f.locals, &d.tracks);
        Some((plan(&f.locals, d, &m, f.fields), m.iter().filter(|x| x.is_none()).count(), d.tracks.len()))
    }
    /// Writes the changes (the values before kept first).
    fn tagf_apply(&mut self) {
        let hwnd = self.hwnd.0 as isize;
        let Some((changes, _, _)) = self.tagf_plan() else { return };
        let Some(f) = &self.tag_find else { return };
        if f.saving.is_some() || changes.is_empty() { return; }
        let d = f.detail.lock().unwrap().as_ref().and_then(|x| x.1.clone()).unwrap_or_default();
        let discs = d.tracks.iter().map(|t| t.disc).max().unwrap_or(1);
        let per_disc = |disc: u32| d.tracks.iter().filter(|t| t.disc == disc).count() as u32;
        let mut jobs: Vec<(std::path::PathBuf, tagw::Edit)> = Vec::new();
        let mut touched = Vec::new();
        for (i, l) in f.locals.iter().enumerate() {
            let mine: Vec<&Change> = changes.iter().filter(|c| c.0 == i).collect();
            if mine.is_empty() { continue; }
            let mut e = tagw::Edit::default();
            let num = |s: &str| s.parse::<u32>().unwrap_or(0);
            let disc = mine.iter().find(|c| c.1 == 6).map(|c| num(&c.3)).unwrap_or_else(|| num(&l.vals[6]).max(1));
            for c in &mine {
                let v = Some(c.3.clone());
                match c.1 { 0 => e.title = v, 1 => e.artist = v, 2 => e.album = v, 3 => e.album_artist = v, 4 => e.year = v, 7 => e.genre = v,
                    5 => e.track = Some((num(&c.3), per_disc(disc))), 6 => e.disc = Some((num(&c.3), discs)), _ => {} }
            }
            jobs.push((self.lib.path(l.id), e));
            touched.push(l.id);
        }
        self.tag_backup(&touched);
        let Some(f) = &mut self.tag_find else { return };
        f.saving = Some((0, jobs.len()));
        f.msg.clear();
        let (done, errors) = (Arc::new(AtomicUsize::new(0)), f.errors.clone());
        errors.lock().unwrap().clear();
        f.done = done.clone();
        let _ = std::thread::Builder::new().name("tags-save".into()).spawn(move || {
            for (p, e) in &jobs {
                if let Err(x) = tagw::write(p, e) { errors.lock().unwrap().push(format!("{}: {x}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())); }
                let n = done.fetch_add(1, Relaxed) + 1;
                unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_TAGFIND, WPARAM(n), LPARAM(1)); }
            }
            unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_TAGFIND, WPARAM(usize::MAX), LPARAM(1)); }
        });
    }
    pub(crate) fn tagf_key(&mut self, k: VIRTUAL_KEY, ctrl: bool) -> bool {
        let Some(f) = &mut self.tag_find else { return false };
        if f.saving.is_some() { return true; }
        match k {
            VK_ESCAPE => self.tagf_close(),
            VK_RETURN => { if f.query.text != f.searched { self.tagf_search(); } else { self.tagf_apply(); } }
            _ => { f.query.key(k, ctrl); }
        }
        true
    }
    pub(crate) fn tagf_char(&mut self, ch: u16) -> bool {
        if let Some(f) = &mut self.tag_find { if f.saving.is_none() { f.query.char(ch); } }
        true
    }
    pub(crate) fn tagf_click(&mut self, c: Click) {
        let Some(f) = &mut self.tag_find else { return };
        if f.saving.is_some() { return; }
        match c {
            Click::TagfRel(i) => {
                let r = f.search.lock().unwrap().rels.get(i as usize).map(|r| (r.src, r.id.clone()));
                f.auto = false;
                if let Some(r) = r { self.tagf_choose(r); }
            }
            Click::TagfField(i) => { f.fields[i as usize] ^= true; f.first = 0; }
            Click::TagfSearch => self.tagf_search(),
            Click::TagfApply => self.tagf_apply(),
            Click::TagfCancel => self.tagf_close(),
            _ => {}
        }
    }

    pub(crate) unsafe fn draw_tagf(&mut self, texts: &mut Vec<Text>) {
        let (l, t, r, b) = self.card_box(900.0, 660.0);
        let plan = self.tagf_plan();
        let Some(f) = &self.tag_find else { return };
        let a = self.lib.album(f.album);
        let n = f.locals.len();
        let sub = format!("{} \u{00b7} {} \u{00b7} {n} song{}", a.title, a.artist, if n == 1 { "" } else { "s" });
        let (saving, sel, fields) = (f.saving, f.sel.clone(), f.fields);
        let (rels, busy, failed) = { let s = f.search.lock().unwrap(); (s.rels.iter().take(4).cloned().collect::<Vec<_>>(), s.busy > 0, s.failed.clone()) };
        let loading = sel.is_some() && plan.is_none() && f.detail.lock().unwrap().as_ref().map_or(true, |d| Some(&d.0) != sel.as_ref());
        let detail_failed = sel.is_some() && f.detail.lock().unwrap().as_ref().is_some_and(|d| Some(&d.0) == sel.as_ref() && d.1.is_none());
        self.card_frame(texts, (l, t, r, b), "Find tags", &sub, saving.is_none().then_some(Click::TagfCancel));
        // the search box and its button
        let fy = t + 80.0;
        let bx = r - 28.0 - self.button_w("Search", false);
        let q = self.tag_find.as_mut().map(|f| std::mem::take(&mut f.query)).unwrap_or_default();
        self.line_box(texts, &q, l + 28.0, fy, bx - 10.0);
        if let Some(f) = &mut self.tag_find { f.query = q; }
        self.card_button(texts, bx, fy, "Search", false, saving.is_none(), Click::TagfSearch);
        // the releases found, the best four
        let (cy, gap) = (t + 126.0, 10.0);
        let cw = ((r - l - 56.0 - 3.0 * gap) / 4.0).floor();
        for (i, rel) in rels.iter().enumerate() {
            let x = l + 28.0 + i as f32 * (cw + gap);
            let on = sel.as_ref() == Some(&(rel.src, rel.id.clone()));
            if on { self.rrect(x - 2.0, cy - 2.0, x + cw + 2.0, cy + 48.0, 7.0, 0xdedede, 255); }
            self.rrect(x, cy, x + cw, cy + 46.0, 6.0, 0x262626, 255);
            texts.push(Text { s: w16(&rel.title), font: F_BODY, r: (x + 12.0, cy + 5.0, x + cw - 10.0, cy + 24.0), color: T1, right: false, spacing: false });
            let info = [rel.year.clone(), if rel.n > 0 { format!("{} tracks", rel.n) } else { String::new() }, rel.src.to_string()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" \u{00b7} ");
            texts.push(Text { s: w16(&info), font: F_SMALL12, r: (x + 12.0, cy + 24.0, x + cw - 10.0, cy + 42.0), color: T3, right: false, spacing: false });
            if saving.is_none() { self.hit((x, cy, cw, 46.0), Click::TagfRel(i as u8)); }
        }
        if rels.is_empty() {
            let why = if busy { "Searching\u{2026}" } else if failed.len() == SOURCES.len() { "Couldn't reach MusicBrainz, iTunes or Deezer. Check the connection and search again." } else { "No releases found. Try fewer words, or just the album's name." };
            texts.push(Text { s: w16(why), font: F_BODY, r: (l + 28.0, cy, r - 28.0, cy + 46.0), color: T2, right: false, spacing: false });
        }
        // which kinds of tag change
        let mut x = l + 28.0;
        for (i, name) in FIELDS.iter().enumerate() { x += self.card_tick(texts, x, t + 190.0, name, fields[i], saving.is_none().then_some(Click::TagfField(i as u8))) + 22.0; }
        // the changes: album-wide ones once, the rest song by song
        let (top, bottom) = (t + 232.0, b - 28.0 - 32.0 - 16.0);
        let Some(f) = &self.tag_find else { return };
        let locals = f.locals.clone();
        let lines: Vec<(String, String, String)> = match &plan { Some((ch, _, _)) => display(&locals, ch), None => Vec::new() };
        let per = (((bottom - top - ROW) / ROW).floor() as usize).max(1);
        if let Some(f) = &mut self.tag_find { f.first = f.first.min(lines.len().saturating_sub(per)); }
        let first = self.tag_find.as_ref().map_or(0, |f| f.first);
        let (c1, c2) = (l + 28.0 + 190.0, l + 28.0 + 190.0 + (r - l - 56.0 - 190.0) / 2.0);
        for (s, x0, x1) in [("Song", l + 28.0, c1 - 10.0), ("Now", c1, c2 - 10.0), ("Becomes", c2, r - 28.0)] {
            texts.push(Text { s: w16(s), font: F_SMALL12, r: (x0, top, x1, top + ROW), color: T3, right: false, spacing: false });
        }
        self.rect(l + 28.0, top + ROW - 1.0, r - 28.0, top + ROW, 0x2a2a2a);
        if lines.is_empty() {
            let why = if loading { "Loading the release's tracks\u{2026}" } else if detail_failed { "Couldn't load this release's tracks. Choose another, or search again." } else if plan.is_some() { "Nothing to change: the tags already match this release." } else { "" };
            texts.push(Text { s: w16(why), font: F_BODY, r: (l + 28.0, top + ROW + 8.0, r - 28.0, top + 2.0 * ROW + 8.0), color: T2, right: false, spacing: false });
        }
        for (k, (song, old, new)) in lines.iter().skip(first).take(per).enumerate() {
            let y = top + ROW + k as f32 * ROW;
            texts.push(Text { s: w16(song), font: F_SMALL12, r: (l + 28.0, y, c1 - 10.0, y + ROW), color: T2, right: false, spacing: false });
            texts.push(Text { s: w16(old), font: F_BODY, r: (c1, y, c2 - 10.0, y + ROW), color: T3, right: false, spacing: false });
            texts.push(Text { s: w16(new), font: F_BODY, r: (c2, y, r - 28.0, y + ROW), color: 0xe0c48c, right: false, spacing: false });
        }
        if lines.len() > per {
            let (h, y) = ((bottom - top - ROW) * per as f32 / lines.len() as f32, top + ROW + (bottom - top - ROW) * first as f32 / lines.len() as f32);
            self.rrect(r - 22.0, y, r - 19.0, y + h.max(16.0), 1.5, 0x4a4a4a, 255);
        }
        // at the bottom: what it comes to, Cancel and Apply
        let by = b - 28.0 - 32.0;
        let (nch, files, unmatched) = match &plan { Some((ch, u, _)) => (ch.len(), { let mut v: Vec<usize> = ch.iter().map(|c| c.0).collect(); v.dedup(); v.len() }, *u), None => (0, 0, 0) };
        let msg = match (saving, &self.tag_find) {
            (Some((d, tt)), _) => format!("Saving {d} of {tt} files\u{2026}"),
            (None, Some(f)) if !f.msg.is_empty() => f.msg.clone(),
            _ if plan.is_some() => {
                let mut m = format!("{nch} change{} in {files} file{}", if nch == 1 { "" } else { "s" }, if files == 1 { "" } else { "s" });
                if unmatched > 0 { m += &format!(" \u{00b7} {unmatched} song{} not matched, left as {}", if unmatched == 1 { "" } else { "s" }, if unmatched == 1 { "it is" } else { "they are" }); }
                if nch > 0 { m += " \u{00b7} the values before are kept"; }
                m
            }
            _ => String::new(),
        };
        let ax = r - 28.0 - self.button_w("Apply changes", true);
        let cx = ax - 10.0 - self.button_w("Cancel", false);
        self.card_button(texts, ax, by, "Apply changes", true, nch > 0 && saving.is_none(), Click::TagfApply);
        self.card_button(texts, cx, by, "Cancel", false, saving.is_none(), Click::TagfCancel);
        texts.push(Text { s: w16(&msg), font: F_SMALL12, r: (l + 28.0, by, cx - 16.0, by + 32.0), color: T2, right: false, spacing: false });
    }
}

/// How well a release fits the album: its name (exactly, then alike), then how near its track count is; then MusicBrainz's (its titles are
/// the release's own), iTunes', Deezer's (Deezer's add what they're from to titles), and one that knows its year.
fn fit(r: &Rel, title: &str, n: usize) -> i32 {
    let (a, b) = (library::norm(&r.title), library::norm(title));
    // (spelled the very same way first: an edition that writes the name differently would rename the album)
    let name = if r.title.trim().eq_ignore_ascii_case(title.trim()) { 210 } else if a == b { 200 } else if !a.is_empty() && !b.is_empty() && (a.contains(&b) || b.contains(&a)) { 100 } else { 0 };
    let src = match r.src { "MusicBrainz" => 4, "iTunes" => 2, _ => 0 };
    name - 10 * if r.n == 0 { 3 } else { (r.n as i32 - n as i32).abs().min(10) } + src + i32::from(!r.year.is_empty())
}

/// Each song's track on the release (None: no match): the same disc and number when the length or title agrees; else
/// the same title; else the only unmatched track within 2 s of its length.
fn matches(locals: &[Local], tracks: &[RTrack]) -> Vec<Option<usize>> {
    let mut used = vec![false; tracks.len()];
    let mut m: Vec<Option<usize>> = vec![None; locals.len()];
    let num = |s: &str| s.parse::<u32>().unwrap_or(0);
    let close = |a: f32, b: f32, by: f32| a <= 0.0 || b <= 0.0 || (a - b).abs() <= by;
    for (i, l) in locals.iter().enumerate() {
        let (disc, no) = (num(&l.vals[6]).max(1), num(&l.vals[5]));
        if no == 0 { continue; }
        if let Some(k) = (0..tracks.len()).find(|&k| !used[k] && tracks[k].disc.max(1) == disc && tracks[k].no == no && (close(l.secs, tracks[k].secs, 5.0) || library::norm(&l.vals[0]) == library::norm(&tracks[k].title))) { used[k] = true; m[i] = Some(k); }
    }
    for (i, l) in locals.iter().enumerate() {
        if m[i].is_some() { continue; }
        let t = library::norm(&l.vals[0]);
        let c: Vec<usize> = (0..tracks.len()).filter(|&k| !used[k] && !t.is_empty() && library::norm(&tracks[k].title) == t).collect();
        if c.len() == 1 { used[c[0]] = true; m[i] = Some(c[0]); }
    }
    for (i, l) in locals.iter().enumerate() {
        if m[i].is_some() || l.secs <= 0.0 { continue; }
        let c: Vec<usize> = (0..tracks.len()).filter(|&k| !used[k] && tracks[k].secs > 0.0 && (tracks[k].secs - l.secs).abs() <= 2.0).collect();
        if c.len() == 1 { used[c[0]] = true; m[i] = Some(c[0]); }
    }
    m
}
/// The changes a release makes to the matched songs, for the kinds chosen.
fn plan(locals: &[Local], d: &Detail, m: &[Option<usize>], fields: [bool; 6]) -> Vec<Change> {
    let discs = d.tracks.iter().map(|t| t.disc).max().unwrap_or(1);
    let mut out = Vec::new();
    for (i, l) in locals.iter().enumerate() {
        let Some(k) = m[i] else { continue };
        let rt = &d.tracks[k];
        let mut want: Vec<(usize, String)> = Vec::new();
        if fields[0] { want.push((0, rt.title.clone())); }
        if fields[1] { want.push((1, if rt.artist.is_empty() { d.artist.clone() } else { rt.artist.clone() })); want.push((3, d.artist.clone())); }
        if fields[2] { want.push((2, d.title.clone())); }
        if fields[3] { want.push((4, d.year.clone())); }
        if fields[4] { want.push((7, d.genre.clone())); }
        if fields[5] {
            if rt.no > 0 { want.push((5, rt.no.to_string())); }
            if discs > 1 || !l.vals[6].is_empty() { want.push((6, rt.disc.max(1).to_string())); }
        }
        for (f, new) in want {
            let new = new.trim().to_string();
            if new.is_empty() { continue; } // nothing known: what's there stays
            let old = l.vals[f].trim();
            let same = if f == 7 { old.split("; ").any(|g| g.eq_ignore_ascii_case(&new)) } else { old == new };
            if !same { out.push((i, f, old.to_string(), new)); }
        }
    }
    out
}
/// The changes as rows: (song, now, becomes). One the same in every song it touches shows once, as the album's.
fn display(locals: &[Local], ch: &[Change]) -> Vec<(String, String, String)> {
    const NAMES: [&str; 8] = ["Title", "Artist", "Album", "Album artist", "Year", "Track", "Disc", "Genre"];
    let mut rows = Vec::new();
    let mut whole = [false; 8];
    for f in [2usize, 3, 4, 7] {
        let these: Vec<&Change> = ch.iter().filter(|c| c.1 == f).collect();
        if these.len() > 1 && these.iter().all(|c| c.2 == these[0].2 && c.3 == these[0].3) {
            whole[f] = true;
            let old = if these[0].2.is_empty() { "(none)".to_string() } else { these[0].2.clone() };
            rows.push((format!("{} \u{00b7} {} songs", NAMES[f], these.len()), old, these[0].3.clone()));
        }
    }
    for c in ch.iter().filter(|c| !whole[c.1]) {
        let l = &locals[c.0];
        let no = if l.vals[5].is_empty() { String::new() } else { format!("{}. ", l.vals[5]) };
        let old = if c.2.is_empty() { "(none)".to_string() } else { c.2.clone() };
        rows.push((format!("{no}{} \u{00b7} {}", l.vals[0], NAMES[c.1]), old, c.3.clone()));
    }
    rows
}

// ---------- the sources

fn num(j: &J) -> f64 { match j { J::Num(n) => *n, J::Str(s) => s.parse().unwrap_or(0.0), _ => 0.0 } }
fn s(j: &J) -> String { j.str().unwrap_or("").trim().to_string() }
fn year(d: &str) -> String { d.get(..4).filter(|y| y.bytes().all(|b| b.is_ascii_digit())).unwrap_or("").to_string() }
/// MusicBrainz's way of writing who made it: the names and what joins them ("A feat. B").
fn credit(j: &J) -> String { j.arr().iter().map(|c| format!("{}{}", s(c.get("name")), c.get("joinphrase").str().unwrap_or(""))).collect::<String>().trim().to_string() }
/// MusicBrainz answers a client about once a second and turns the rest away as busy: asked again a little later.
fn mb_get(url: &str) -> Option<J> {
    (0..4).find_map(|k| {
        if k > 0 { std::thread::sleep(std::time::Duration::from_millis(1100 * k)); }
        net::get(url, 8 << 20).and_then(|b| json::parse(&b)).filter(|j| j.get("error") == &J::Null)
    })
}
fn mb_search(q: &str) -> Option<Vec<Rel>> {
    let q: String = q.chars().flat_map(|c| { let e = "+-&|!(){}[]^\"~*?:\\/".contains(c); e.then_some('\\').into_iter().chain(std::iter::once(c)) }).collect();
    let j = mb_get(&format!("https://musicbrainz.org/ws/2/release/?query={}&fmt=json&limit=8", net::enc(&q)))?;
    Some(j.get("releases").arr().iter().map(|r| Rel { src: "MusicBrainz", id: s(r.get("id")), title: s(r.get("title")), artist: credit(r.get("artist-credit")), year: year(&s(r.get("date"))), n: num(r.get("track-count")) as u32, score: 0 }).filter(|r| !r.id.is_empty()).collect())
}
fn mb_detail(id: &str) -> Option<Detail> {
    let j = mb_get(&format!("https://musicbrainz.org/ws/2/release/{id}?inc=recordings+artist-credits+genres&fmt=json"))?;
    let genre = j.get("genres").arr().iter().max_by_key(|g| num(g.get("count")) as i64).map(|g| title_case(&s(g.get("name")))).unwrap_or_default();
    let mut tracks = Vec::new();
    for (mi, m) in j.get("media").arr().iter().enumerate() {
        let disc = (num(m.get("position")) as u32).max(mi as u32 + 1);
        for (ti, t) in m.get("tracks").arr().iter().enumerate() {
            let no = num(t.get("position")) as u32;
            tracks.push(RTrack { disc, no: if no > 0 { no } else { ti as u32 + 1 }, title: s(t.get("title")), artist: credit(t.get("artist-credit")), secs: num(t.get("length")) as f32 / 1000.0 });
        }
    }
    Some(Detail { title: s(j.get("title")), artist: credit(j.get("artist-credit")), year: year(&s(j.get("date"))), genre, tracks })
}
fn itunes_search(q: &str) -> Option<Vec<Rel>> {
    let j = json::parse(&net::get(&format!("https://itunes.apple.com/search?term={}&media=music&entity=album&limit=8", net::enc(q)), 4 << 20)?)?;
    Some(j.get("results").arr().iter().map(|r| Rel { src: "iTunes", id: (num(r.get("collectionId")) as u64).to_string(), title: s(r.get("collectionName")), artist: s(r.get("artistName")), year: year(&s(r.get("releaseDate"))), n: num(r.get("trackCount")) as u32, score: 0 }).filter(|r| r.id != "0").collect())
}
fn itunes_detail(id: &str) -> Option<Detail> {
    let j = json::parse(&net::get(&format!("https://itunes.apple.com/lookup?id={id}&entity=song&limit=500"), 8 << 20)?)?;
    let res = j.get("results").arr();
    let c = res.iter().find(|r| r.get("wrapperType").str() == Some("collection"))?;
    let tracks = res.iter().filter(|r| r.get("wrapperType").str() == Some("track")).map(|t| RTrack { disc: num(t.get("discNumber")) as u32, no: num(t.get("trackNumber")) as u32, title: s(t.get("trackName")), artist: s(t.get("artistName")), secs: num(t.get("trackTimeMillis")) as f32 / 1000.0 }).collect();
    // iTunes adds " - Single" / " - EP" to the release's name
    let title = s(c.get("collectionName"));
    let title = title.strip_suffix(" - Single").or_else(|| title.strip_suffix(" - EP")).unwrap_or(&title).to_string();
    Some(Detail { title, artist: s(c.get("artistName")), year: year(&s(c.get("releaseDate"))), genre: s(c.get("primaryGenreName")), tracks })
}
fn deezer_search(q: &str) -> Option<Vec<Rel>> {
    let j = json::parse(&net::get(&format!("https://api.deezer.com/search/album?q={}&limit=8", net::enc(q)), 4 << 20)?)?;
    if j.get("data") == &J::Null { return None; }
    Some(j.get("data").arr().iter().map(|r| Rel { src: "Deezer", id: (num(r.get("id")) as u64).to_string(), title: s(r.get("title")), artist: s(r.get("artist").get("name")), year: String::new(), n: num(r.get("nb_tracks")) as u32, score: 0 }).filter(|r| r.id != "0").collect())
}
fn deezer_detail(id: &str) -> Option<Detail> {
    let a = json::parse(&net::get(&format!("https://api.deezer.com/album/{id}"), 4 << 20)?)?;
    let t = json::parse(&net::get(&format!("https://api.deezer.com/album/{id}/tracks?limit=500"), 8 << 20)?)?;
    if a.get("error") != &J::Null || t.get("error") != &J::Null { return None; }
    let tracks = t.get("data").arr().iter().map(|x| RTrack { disc: num(x.get("disk_number")) as u32, no: num(x.get("track_position")) as u32, title: s(x.get("title")), artist: s(x.get("artist").get("name")), secs: num(x.get("duration")) as f32 }).collect();
    // (Deezer names its genres in the language of the country asking: not used)
    Some(Detail { title: s(a.get("title")), artist: s(a.get("artist").get("name")), year: year(&s(a.get("release_date"))), genre: String::new(), tracks })
}
/// "video game music" → "Video Game Music" (MusicBrainz's genres are lower case).
fn title_case(g: &str) -> String { g.split(' ').map(|w| { let mut c = w.chars(); c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default() }).collect::<Vec<String>>().join(" ") }

#[cfg(test)]
mod tests {
    use super::*;
    fn local(title: &str, no: &str, disc: &str, secs: f32) -> Local { Local { id: 0, vals: [title.into(), "Toby Fox".into(), "Album".into(), "Toby Fox".into(), String::new(), no.into(), disc.into(), "Soundtrack".into()], secs } }
    fn rt(disc: u32, no: u32, title: &str, secs: f32) -> RTrack { RTrack { disc, no, title: title.into(), artist: "Toby Fox".into(), secs } }
    #[test]
    fn matches_by_number_then_title_then_length() {
        let locals = [local("flower man", "1", "", 100.0), local("Shop", "", "", 50.0), local("untitled", "", "", 200.5), local("Extra", "9", "", 30.0)];
        let tracks = [rt(1, 1, "Flower Man", 101.0), rt(1, 2, "Shop", 49.0), rt(1, 3, "Garden", 199.0)];
        assert_eq!(matches(&locals, &tracks), vec![Some(0), Some(1), Some(2), None]);
        // a number that agrees but a different length and title: not the same song
        assert_eq!(matches(&[local("Other", "1", "", 300.0)], &tracks), vec![None]);
    }
    #[test]
    fn plans_only_what_differs() {
        let locals = [local("flower man", "1", "", 100.0), local("Shop", "2", "", 50.0)];
        let d = Detail { title: "DELTARUNE Chapter 5".into(), artist: "Toby Fox".into(), year: "2026".into(), genre: "Soundtrack".into(), tracks: vec![rt(1, 1, "Flower Man", 100.0), rt(1, 2, "Shop", 50.0)] };
        let m = matches(&locals, &d.tracks);
        let ch = plan(&locals, &d, &m, [true, false, true, true, true, true]);
        // the title of the first; album and year of both; genre and numbers already agree
        assert_eq!(ch.iter().filter(|c| c.1 == 0).count(), 1);
        assert_eq!(ch.iter().filter(|c| c.1 == 2 || c.1 == 4).count(), 4);
        assert!(!ch.iter().any(|c| c.1 == 7 || c.1 == 5 || c.1 == 6 || c.1 == 1));
        let rows = display(&locals, &ch);
        assert_eq!(rows[0], ("Album \u{00b7} 2 songs".to_string(), "Album".to_string(), "DELTARUNE Chapter 5".to_string()));
        assert_eq!(rows.len(), 3);
    }
}
