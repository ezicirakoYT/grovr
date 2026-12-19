//! The tag editor: a card in the middle of the window (the page dimmed behind it) for the tracks a right-click chose:
//! the fields on the left (a label over each box), the cover large on the right; for several tracks, a field they don't share shows "Various" and is left as each file has it unless
//! something is typed. The cover can be changed (a picture file) or removed. Saving writes into the files themselves
//! (tagw/) on a thread of its own, the values before kept in tag_backup.jsonl in the library folder, then rescans.
use crate::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// Posted while saving: wparam = files done (usize::MAX when all are).
pub const WM_TAGS: u32 = 0x8000 + 14;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Key { Title, Artist, Album, AlbumArtist, Year, Track, Disc, Genre, Composer, Comment }
const KEYS: [(Key, &str); 10] = [(Key::Title, "Title"), (Key::Artist, "Artist"), (Key::Album, "Album"), (Key::AlbumArtist, "Album artist"), (Key::Year, "Year"),
    (Key::Track, "Track"), (Key::Disc, "Disc"), (Key::Genre, "Genre"), (Key::Composer, "Composer"), (Key::Comment, "Comment")];

/// A field: its text, what the tracks had (None: they differ, or it isn't known), the caret, all of it chosen.
struct Field { key: Key, text: Vec<u16>, orig: Option<String>, caret: usize, all: bool }

/// Replace: the picture's bytes, and it at the cover's size (made once).
pub(crate) enum CoverEdit { Keep, Replace(Vec<u8>, Option<(u32, ts::Pixmap)>), Remove }

pub(crate) struct TagEdit {
    tracks: Vec<u64>, paths: Vec<PathBuf>, fields: Vec<Field>, focus: Option<usize>, pub cover: CoverEdit,
    /// While saving: (files done, of how many); then what happened.
    saving: Option<(usize, usize)>, msg: String, errors: Arc<Mutex<Vec<String>>>,
}

/// A string for JSON (the backup).
fn js(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() { match c { '"' => o.push_str("\\\""), '\\' => o.push_str("\\\\"), '\n' => o.push_str("\\n"), '\r' => o.push_str("\\r"), c if (c as u32) < 32 => o.push_str(&format!("\\u{:04x}", c as u32)), c => o.push(c) } }
    o.push('"');
    o
}

impl App {
    /// Opens the editor for these tracks (those whose files can take tags).
    pub(crate) fn tag_open(&mut self, tracks: Vec<u64>) {
        let tracks: Vec<u64> = tracks.into_iter().filter(|&t| tagw::can_write(&self.lib.path(t))).collect();
        if tracks.is_empty() { return; }
        let vals: Vec<[String; 8]> = tracks.iter().map(|&t| self.lib.tag_values(t)).collect();
        let fields = KEYS.iter().enumerate().map(|(k, &(key, _))| {
            // the same in every track: shown; else (or not in the library: composer, comment) left as each file has it
            let orig = if k < 8 { let v = &vals[0][k]; vals.iter().all(|x| &x[k] == v).then(|| v.clone()) } else { None };
            let text = w16(orig.as_deref().unwrap_or(""));
            Field { key, caret: text.len(), text, orig, all: false }
        }).collect();
        let paths = tracks.iter().map(|&t| self.lib.path(t)).collect();
        self.tags = Some(TagEdit { tracks, paths, fields, focus: None, cover: CoverEdit::Keep, saving: None, msg: String::new(), errors: Arc::default() });
        // one track: its title chosen, ready to retype; several: nothing chosen (a title typed would rename them all)
        if let Some(e) = &mut self.tags { if e.tracks.len() == 1 { e.focus = Some(0); if let Some(f) = e.fields.first_mut() { f.all = !f.text.is_empty(); } } }
        self.focus = false;
    }
    pub(crate) fn tag_close(&mut self) { if self.tags.as_ref().is_some_and(|e| e.saving.is_some()) { return; } self.tags = None; }

    /// A key while the editor has a field chosen. True when it was the editor's.
    pub(crate) fn tag_key(&mut self, k: VIRTUAL_KEY, ctrl: bool) -> bool {
        let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
        let Some(e) = &mut self.tags else { return false };
        if e.saving.is_some() { return true; }
        match k {
            VK_ESCAPE => { self.tag_close(); return true; }
            VK_RETURN => { self.tag_save(); return true; }
            VK_TAB => { let n = e.fields.len(); e.focus = Some(match e.focus { Some(i) if shift => (i + n - 1) % n, Some(i) => (i + 1) % n, None => 0 }); if let Some(f) = e.focus.map(|i| &mut e.fields[i]) { f.caret = f.text.len(); f.all = !f.text.is_empty(); } return true; }
            _ => {}
        }
        let Some(i) = e.focus else { return false };
        let f = &mut e.fields[i];
        let n = f.text.len();
        match k {
            VK_BACK => { if f.all { f.text.clear(); f.caret = 0; } else if f.caret > 0 { f.caret -= 1; f.text.remove(f.caret); } f.all = false; }
            VK_DELETE => { if f.all { f.text.clear(); f.caret = 0; } else if f.caret < n { f.text.remove(f.caret); } f.all = false; }
            VK_LEFT => { f.caret = if f.all { 0 } else { f.caret.saturating_sub(1) }; f.all = false; }
            VK_RIGHT => { f.caret = if f.all { n } else { (f.caret + 1).min(n) }; f.all = false; }
            VK_HOME => { f.caret = 0; f.all = false; }
            VK_END => { f.caret = n; f.all = false; }
            VK_A if ctrl => f.all = n > 0,
            VK_C if ctrl => { if f.all { unsafe { searchbox::clip_set(&f.text) } } }
            VK_X if ctrl => { if f.all { unsafe { searchbox::clip_set(&f.text) }; f.text.clear(); f.caret = 0; f.all = false; } }
            VK_V if ctrl => {
                if let Some(v) = unsafe { searchbox::clip_get() } {
                    let v: Vec<u16> = v.into_iter().map(|c| if c == 13 || c == 10 || c == 9 { 32 } else { c }).filter(|&c| c >= 32).collect();
                    if f.all { f.text.clear(); f.caret = 0; f.all = false; }
                    f.text.splice(f.caret..f.caret, v.iter().copied());
                    f.caret += v.len();
                }
            }
            _ => return false,
        }
        true
    }
    pub(crate) fn tag_char(&mut self, ch: u16) -> bool {
        let Some(e) = &mut self.tags else { return false };
        let Some(i) = e.focus else { return false };
        if ch < 32 || ch == 127 || e.saving.is_some() { return ch >= 32; }
        let f = &mut e.fields[i];
        if f.all { f.text.clear(); f.caret = 0; f.all = false; }
        f.text.insert(f.caret, ch);
        f.caret += 1;
        true
    }
    pub(crate) fn tag_click(&mut self, c: Click) {
        let Some(e) = &mut self.tags else { return };
        match c {
            Click::TagField(i) => { let i = i as usize; if e.focus != Some(i) { e.focus = Some(i); let f = &mut e.fields[i]; f.caret = f.text.len(); f.all = false; } }
            Click::TagCover(0) => self.pick_cover = true,
            Click::TagCover(_) => e.cover = CoverEdit::Remove,
            Click::TagSave => self.tag_save(),
            Click::TagCancel => self.tag_close(),
            _ => {}
        }
    }
    /// The picture chosen for the cover (JPEG or PNG only: what every tag format holds).
    pub(crate) fn tag_cover_file(&mut self, p: &str) {
        let Some(e) = &mut self.tags else { return };
        match std::fs::read(p) {
            Ok(b) if b.starts_with(&[0xff, 0xd8]) || b.starts_with(b"\x89PNG") => { e.cover = CoverEdit::Replace(b, None); e.msg.clear(); }
            Ok(_) => e.msg = "The cover must be a JPEG or PNG picture.".into(),
            Err(x) => e.msg = format!("Couldn't read the picture: {x}"),
        }
    }

    /// Writes the changes into the files, on a thread (the window shows how far it is), the values before kept.
    fn tag_save(&mut self) {
        let Some(e) = &mut self.tags else { return };
        if e.saving.is_some() { return; }
        let mut ed = tagw::Edit::default();
        let num = |s: &str| -> (u32, u32) { let mut it = s.split('/'); let a = it.next().unwrap_or("").trim().parse().unwrap_or(0); let b = it.next().unwrap_or("").trim().parse().unwrap_or(0); (a, b) };
        for f in &e.fields {
            let t = String::from_utf16_lossy(&f.text).trim().to_string();
            // a field the tracks shared, changed; or one they didn't share, typed into
            let changed = match &f.orig { Some(o) => *o != t, None => !t.is_empty() };
            if !changed { continue; }
            let v = Some(t.clone());
            match f.key {
                Key::Title => ed.title = v, Key::Artist => ed.artist = v, Key::Album => ed.album = v, Key::AlbumArtist => ed.album_artist = v,
                Key::Year => ed.year = v, Key::Genre => ed.genre = v, Key::Composer => ed.composer = v, Key::Comment => ed.comment = v,
                Key::Track => ed.track = Some(num(&t)), Key::Disc => ed.disc = Some(num(&t)),
            }
        }
        match &e.cover { CoverEdit::Keep => {} CoverEdit::Replace(b, _) => ed.cover = Some(Some(b.clone())), CoverEdit::Remove => ed.cover = Some(None) }
        if ed.is_empty() { self.tag_close(); return; }
        let tracks = e.tracks.clone();
        self.tag_backup(&tracks);
        let Some(e) = &mut self.tags else { return };
        let paths = e.paths.clone();
        let errors = e.errors.clone();
        errors.lock().unwrap().clear();
        e.saving = Some((0, paths.len()));
        e.msg.clear();
        let hwnd = self.hwnd.0 as isize;
        let done = Arc::new(AtomicUsize::new(0));
        let _ = std::thread::Builder::new().name("tags".into()).spawn(move || {
            for p in &paths {
                if let Err(x) = tagw::write(p, &ed) { errors.lock().unwrap().push(format!("{}: {x}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())); }
                let n = done.fetch_add(1, Relaxed) + 1;
                unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_TAGS, WPARAM(n), LPARAM(0)); }
            }
            unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_TAGS, WPARAM(usize::MAX), LPARAM(0)); }
        });
    }
    /// The values these tracks have, kept before they're changed: one line per file in tag_backup.jsonl.
    pub(crate) fn tag_backup(&self, tracks: &[u64]) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let mut log = String::new();
        for &t in tracks {
            let v = self.lib.tag_values(t);
            let names = ["title", "artist", "album", "album_artist", "year", "track", "disc", "genre"];
            let before = names.iter().zip(&v).map(|(n, x)| format!("{}:{}", js(n), js(x))).collect::<Vec<_>>().join(",");
            log.push_str(&format!("{{\"time\":{now},\"path\":{},\"before\":{{{before}}}}}\n", js(&self.lib.path(t).to_string_lossy())));
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.lib.dir.join("tag_backup.jsonl")) { let _ = f.write_all(log.as_bytes()); }
    }
    /// The saving thread's news.
    pub(crate) fn tag_progress(&mut self, n: usize) {
        let Some(e) = &mut self.tags else { return };
        let Some((_, total)) = e.saving else { return };
        if n != usize::MAX { e.saving = Some((n, total)); return; }
        e.saving = None;
        let errs = e.errors.lock().unwrap().clone();
        // the library learns the new tags (the folder watcher's news of these writes is let pass)
        self.quiet_until = Some(Instant::now() + std::time::Duration::from_secs(12));
        self.start_scan();
        if errs.is_empty() { self.tag_close(); return; }
        if let Some(e) = &mut self.tags { e.msg = format!("{} of {} couldn't be saved: {}", errs.len(), total, errs[0]); }
    }

    /// The card's box (l, t, r, b) and each field's box (l, t, r) under its label.
    fn tag_geo(&self) -> ((f32, f32, f32, f32), Vec<(f32, f32, f32)>) {
        let (cw, ch) = ((self.w - 80.0).min(780.0), (self.h - 60.0).min(560.0));
        let (l, t) = (((self.w - cw) / 2.0).round(), ((self.h - ch) / 2.0).round());
        let (r, b) = (l + cw, t + ch);
        let (fl, fr) = (l + 28.0, r - 28.0 - 200.0 - 28.0); // the fields' column (the cover's is on the right)
        let row = |k: f32| t + 78.0 + k * 54.0 + 18.0;
        let third = (fr - fl - 24.0) / 3.0;
        let half = (fr - fl - 12.0) / 2.0;
        let geo = vec![
            (fl, row(0.0), fr), (fl, row(1.0), fr), (fl, row(2.0), fr), (fl, row(3.0), fr),           // title, artist, album, album artist
            (fl, row(4.0), fl + third), (fl + third + 12.0, row(4.0), fl + 2.0 * third + 12.0), (fl + 2.0 * third + 24.0, row(4.0), fr), // year, track, disc
            (fl, row(5.0), fl + half), (fl + half + 12.0, row(5.0), fr),                              // genre, composer
            (fl, row(6.0), fr),                                                                        // comment
        ];
        ((l, t, r, b), geo)
    }
    /// The card, over everything.
    pub(crate) unsafe fn draw_tags(&mut self, texts: &mut Vec<Text>) {
        let Some(e) = &self.tags else { return };
        let (n, first, saving) = (e.tracks.len(), e.tracks[0], e.saving);
        let cover = match &e.cover { CoverEdit::Keep => 0, CoverEdit::Replace(..) => 1, CoverEdit::Remove => 2 };
        let ((l, t, r, b), geo) = self.tag_geo();
        // the chosen picture at the cover's size, made once
        let cpx = (200.0 * self.s).round() as u32;
        let wic = self.wic.clone();
        if let Some(TagEdit { cover: CoverEdit::Replace(bytes, img), .. }) = &mut self.tags {
            if img.as_ref().map_or(true, |x| x.0 != cpx) { *img = decode_fill(&wic, bytes, cpx, cpx, 0.5).map(|p| (cpx, p)); }
        }
        // the page dimmed, and nothing under the card answers the pointer
        self.rrect(0.0, 0.0, self.w, self.h, 0.0, 0x000000, 150);
        self.hit((0.0, 0.0, self.w, self.h), Click::Block);
        for k in (1..=5).rev() { let e = k as f32 * 4.0; self.rrect(l - e * 0.5, t - e * 0.3 + 8.0, r + e * 0.5, b + e + 6.0, 12.0 + e, 0x000000, 30); }
        self.rrect(l, t, r, b, 12.0, 0x1c1c1c, 255);
        // what's being edited
        texts.push(Text { s: w16("Edit tags"), font: F_PANEL_TITLE, r: (l + 28.0, t + 20.0, r - 60.0, t + 46.0), color: T1, right: false, spacing: false });
        let sub = if n == 1 { self.lib.path(first).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default() } else { format!("{n} tracks \u{00b7} a field they don't share is left as each file has it unless you type in it") };
        texts.push(Text { s: w16(&sub), font: F_SMALL12, r: (l + 28.0, t + 46.0, r - 28.0, t + 64.0), color: T3, right: false, spacing: false });
        self.icon(&self.ic.close16, r - 40.0, t + 22.0, 16.0, T2);
        if saving.is_none() { self.hit((r - 48.0, t + 14.0, 32.0, 32.0), Click::TagCancel); }
        // the cover, large, with its buttons under it
        let (cx, cy, cs) = (r - 28.0 - 200.0, t + 96.0, 200.0);
        let album = self.lib.track(first).album;
        match cover {
            0 => self.small_cover(album, cx, cy, cs),
            1 if matches!(&self.tags, Some(TagEdit { cover: CoverEdit::Replace(_, Some(_)), .. })) => { if let Some(TagEdit { cover: CoverEdit::Replace(_, Some((_, img))), .. }) = &self.tags { self.draw_pix(img, cx, cy); } }
            1 => { self.rrect(cx, cy, cx + cs, cy + cs, 6.0, 0x243024, 255); texts.push(Text { s: w16("New cover chosen"), font: F_BODY, r: (cx, cy, cx + cs, cy + cs), color: T1, right: false, spacing: false }.centered(self.text_w(&w16("New cover chosen"), F_BODY))); }
            _ => { self.rrect(cx, cy, cx + cs, cy + cs, 6.0, 0x262626, 255); texts.push(Text { s: w16("No cover"), font: F_BODY, r: (cx, cy, cx + cs, cy + cs), color: T3, right: false, spacing: false }.centered(self.text_w(&w16("No cover"), F_BODY))); }
        }
        let bw = (cs - 10.0) / 2.0;
        let (x1, x2) = (cx, cx + bw + 10.0);
        for (x, label, k) in [(x1, "Change\u{2026}", 0u8), (x2, "Remove", 1u8)] {
            self.rrect(x, cy + cs + 12.0, x + bw, cy + cs + 42.0, 5.0, 0x262626, 255);
            texts.push(Text { s: w16(label), font: F_BODY, r: (x, cy + cs + 12.0, x + bw, cy + cs + 42.0), color: if saving.is_none() { T1 } else { T3 }, right: false, spacing: false }.centered(self.text_w(&w16(label), F_BODY)));
            if saving.is_none() { self.hit((x, cy + cs + 12.0, bw, 30.0), Click::TagCover(k)); }
        }
        // the fields: a label over each box
        let blink = self.caret_on;
        for (i, &(fl, fy, fr)) in geo.iter().enumerate() {
            let Some(e) = &self.tags else { return };
            let f = &e.fields[i];
            let on = e.focus == Some(i);
            let (text, caret, all, known) = (f.text.clone(), f.caret.min(f.text.len()), f.all, f.orig.is_some());
            texts.push(Text { s: w16(KEYS[i].1), font: F_SMALL12, r: (fl, fy - 18.0, fr, fy - 2.0), color: T3, right: false, spacing: false });
            self.rrect(fl, fy, fr, fy + 30.0, 5.0, if on { 0x2a2a2a } else { 0x232323 }, 255);
            if on { self.rrect(fl, fy + 29.0, fr, fy + 30.0, 0.0, 0x6a6a6a, 255); }
            self.hit((fl, fy - 18.0, fr - fl, 48.0), Click::TagField(i as u8));
            let tx = fl + 10.0;
            if text.is_empty() && !on {
                let ph = if known { "" } else if i >= 8 { "Kept as it is" } else { "Various" };
                texts.push(Text { s: w16(ph), font: F_BODY, r: (tx, fy, fr - 8.0, fy + 30.0), color: T3, right: false, spacing: false });
            } else {
                if on && all { let w = self.text_w(&text, F_BODY); self.rect(tx - 1.0, fy + 7.0, (tx + w + 1.0).min(fr - 6.0), fy + 23.0, 0x3d4a5c); }
                texts.push(Text { s: text.clone(), font: F_BODY, r: (tx, fy, fr - 8.0, fy + 30.0), color: T1, right: false, spacing: false });
                if on && !all && blink { let cx = (tx + self.text_w(&text[..caret], F_BODY)).min(fr - 7.0); self.rect(cx, fy + 7.0, cx + 1.0, fy + 23.0, T1); }
            }
        }
        // Save and Cancel at the bottom right, how it's going at the left
        let busy = saving.is_some();
        let by = b - 28.0 - 32.0;
        let sw = self.text_w(&w16("Save"), F_SEMI) + 44.0;
        let cwid = self.text_w(&w16("Cancel"), F_BODY) + 36.0;
        let sx = r - 28.0 - sw;
        let ccx = sx - 10.0 - cwid;
        self.rrect(sx, by, sx + sw, by + 32.0, 6.0, if busy { 0x3a3a3a } else { 0xdedede }, 255);
        texts.push(Text { s: w16("Save"), font: F_SEMI, r: (sx, by, sx + sw, by + 32.0), color: 0x141414, right: false, spacing: false }.centered(self.text_w(&w16("Save"), F_SEMI)));
        self.rrect(ccx, by, ccx + cwid, by + 32.0, 6.0, 0x262626, 255);
        texts.push(Text { s: w16("Cancel"), font: F_BODY, r: (ccx, by, ccx + cwid, by + 32.0), color: if busy { T3 } else { T1 }, right: false, spacing: false }.centered(self.text_w(&w16("Cancel"), F_BODY)));
        if !busy { self.hit((sx, by, sw, 32.0), Click::TagSave); self.hit((ccx, by, cwid, 32.0), Click::TagCancel); }
        let msg = match (saving, &self.tags) { (Some((d, tt)), _) => format!("Saving {d} of {tt}\u{2026}"), (None, Some(e)) => e.msg.clone(), _ => String::new() };
        if !msg.is_empty() { texts.push(Text { s: w16(&msg), font: F_SMALL12, r: (l + 28.0, by, ccx - 16.0, by + 32.0), color: T2, right: false, spacing: false }); }
    }
}
