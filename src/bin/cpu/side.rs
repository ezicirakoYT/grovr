//! The on-demand side pane (opened from the play bar, the gear or the app menu), the app menu itself, and the
//! dropdowns (Sort, Settings' choices).
use crate::*;

const PANE_PAD: f32 = 22.0;
const MENU_X: f32 = 10.0;
const MENU_Y: f32 = 40.0;
const MENU_W: f32 = 230.0;
const ITEM_H: f32 = 32.0;
/// The Find online submenu's rows (numbered from FIND_SUB in Hot::Ctx and Click::CtxItem), and its width.
pub(crate) const FIND_SUB: usize = 1 << 17;
pub(crate) const FIND_ACTS: [(&str, Act); 3] = [("Cover\u{2026}", Act::FindCover), ("Lyrics\u{2026}", Act::FindLyrics), ("Tags\u{2026}", Act::FindTags)];
const FIND_W: f32 = 150.0;
const BANDS: [&str; 10] = ["32", "64", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
const DROP_TEXT: f32 = 34.0; // a dropdown's names start here (the chosen one's check sits before them)
/// Settings' pages (tabs across its window's top).
pub(crate) const SET_PAGES: [&str; 6] = ["Library", "Playback", "Audio", "Appearance", "Sharing", "About"];
const DROP_MAX: f32 = 380.0; // the widest a dropdown gets (longer names end in an ellipsis)

/// An open dropdown: the control it opened from (Click::Sort, Click::Pick(k)), its choices (and what each stands for,
/// when that's more than its place: the output devices' ids), the chosen one, where it was last drawn (DIPs, in its
/// window), the row the pointer or the arrow keys are on (the settings window's; the main window's is App::hot), and
/// whether it's in the settings window.
pub(crate) struct DropList { pub id: Click, pub items: Vec<String>, pub vals: Vec<String>, pub cur: usize, pub x: f32, pub y: f32, pub w: f32, pub hot: Option<usize>, pub settings: bool }

const Q_ROW: f32 = 32.0; // an Up next row
const Q_HOLD_MS: u32 = 300; // held this long (or moved), a row lifts to be moved
pub(crate) const Q_HOLD_TIMER: usize = 14;
/// An Up next row held to be moved. Rows are counted from the one after the playing track: the one held (`from`),
/// the place it would go (`to`). The pointer's y now and at the press, and how far below the row's top it holds it;
/// the playing track's place then (a change of track calls the move off); whether it has lifted yet.
pub(crate) struct QDrag { from: u64, to: u64, x0: f32, y0: f32, y: f32, grab: f32, qi: u64, lifted: bool }

impl App {
    fn side_x(&self) -> f32 { self.w - SIDE_W }

    pub(crate) unsafe fn draw_side(&mut self, texts: &mut Vec<Text>) {
        let Some(p) = self.pane else { return };
        let (x0, bottom) = (self.side_x(), self.h - BAR);
        self.rect(x0, TOP, self.w, bottom, 0x131313);
        self.hit((x0, TOP, SIDE_W, bottom - TOP), Click::Block);
        let (lx, rx) = (x0 + PANE_PAD, self.w - PANE_PAD);
        let hy = TOP + 20.0;
        let title = match p { Pane::Lyrics => "Lyrics", Pane::Queue => "Up next", Pane::Eq => "Equalizer", Pane::Keys => "Keyboard shortcuts", Pane::About => "About" };
        texts.push(Text { s: w16(title), font: F_SIDE_H, r: (lx, hy, rx - 30.0, hy + 20.0), color: T1, right: false, spacing: false });
        if matches!(p, Pane::Eq | Pane::Keys | Pane::About) {
            self.icon(&self.ic.close16, rx - 15.0, hy + 2.0, 15.0, T2);
            self.hit((rx - 22.0, hy - 4.0, 28.0, 28.0), Click::SideClose);
        }
        let y = hy + 20.0 + 12.0; // (queue_span's top)
        match p {
            Pane::Lyrics => self.side_lyrics(texts, lx, rx, y, bottom),
            Pane::Queue => self.side_queue(texts, lx, rx, hy, y, bottom),
            Pane::Eq => self.side_eq(texts, lx, rx, y),
            Pane::Keys => {
                let keys = [("Play / pause", "Space"), ("Search", "Ctrl+F"), ("Clear search, close", "Esc"), ("Seek 5 s", "← →"), ("Previous / next track", "Ctrl+← →"), ("Go to row", "Ctrl+G"), ("Up a folder", "Backspace"), ("Remove from playlist", "Delete"), ("Settings", "Ctrl+,")];
                for (k, (a, b)) in keys.iter().enumerate() {
                    let ry = y + k as f32 * 34.0;
                    texts.push(Text { s: w16(a), font: F_BODY, r: (lx, ry, rx - 90.0, ry + 34.0), color: T1, right: false, spacing: false });
                    texts.push(Text { s: w16(b), font: F_BODY, r: (rx - 100.0, ry, rx, ry + 34.0), color: T2, right: true, spacing: false });
                }
            }
            Pane::About => {
                texts.push(Text { s: w16("Grovr"), font: F_SIDE_H, r: (lx, y + 4.0, rx, y + 26.0), color: T1, right: false, spacing: false });
                texts.push(Text { s: w16(concat!("Version ", env!("CARGO_PKG_VERSION"), " · a music player for Windows, drawn on the CPU")), font: F_SMALL12, r: (lx, y + 27.0, rx, y + 43.0), color: T3, right: false, spacing: false });
                texts.push(Text { s: w16(&format!("Library: {}", self.lib.dir.display())), font: F_BODY, r: (lx, y + 52.0, rx, y + 72.0), color: T2, right: false, spacing: false });
            }
        }
    }

    /// Synced lyrics: three lines of context above the current one, the current line lit, the next two half lit.
    unsafe fn side_lyrics(&mut self, texts: &mut Vec<Text>, lx: f32, rx: f32, y0: f32, bottom: f32) {
        let ci = self.lyric_index();
        self.lyric_line = ci;
        let Some(ci) = ci else {
            let _ = KillTimer(self.hwnd, 11);
            texts.push(Text { s: w16("No lyrics for this track."), font: F_BODY, r: (lx, y0, rx, y0 + 22.0), color: T2, right: false, spacing: false }.centered(self.text_w(&w16("No lyrics for this track."), F_BODY)).centre_in(lx, rx));
            return;
        };
        let lines: Vec<String> = self.lyrics.as_ref().map(|l| l.1.iter().map(|x| x.1.clone()).collect()).unwrap_or_default();
        // every line laid out once (per track and width): its top in the column and its height
        let width = rx - lx;
        let key = (self.cur(), (width * 10.0) as i32);
        if (self.lyr.track, self.lyr.width) != key || self.lyr.tops.len() != lines.len() {
            let (mut tops, mut hs, mut y) = (Vec::with_capacity(lines.len()), Vec::with_capacity(lines.len()), 0.0f32);
            for l in &lines { let h = self.text_h(&w16(l), F_LYRIC_C, width).max(24.0); tops.push(y); hs.push(h); y += h + 8.0; }
            self.lyr = LyrAnim { track: key.0, width: key.1, tops, hs, off: f32::NAN, cur: Some(ci), prev: None, t: Instant::now() - std::time::Duration::from_secs(1), last: Instant::now() };
        }
        if self.lyr.cur != Some(ci) { self.lyr.prev = self.lyr.cur; self.lyr.cur = Some(ci); self.lyr.t = Instant::now(); }
        // the current line rests a third of the way down; the column glides there (about 90% in 0.28 s)
        let target = (self.lyr.tops[ci] - (bottom - y0) * 0.32).max(0.0);
        let now = Instant::now();
        let dt = now.duration_since(self.lyr.last).as_secs_f32().min(0.1);
        self.lyr.last = now;
        if self.lyr.off.is_nan() { self.lyr.off = target; }
        self.lyr.off += (target - self.lyr.off) * (1.0 - (-dt / 0.12).exp());
        if (target - self.lyr.off).abs() < 0.5 / self.s { self.lyr.off = target; }
        // the lines change colour in one short ease (0.15 s): no pop, and nothing left glowing behind
        let p = (now.duration_since(self.lyr.t).as_secs_f32() / 0.15).min(1.0);
        let p = p * p * (3.0 - 2.0 * p);
        if self.lyr.off != target || p < 1.0 { SetTimer(self.hwnd, 11, 16, None); } else { let _ = KillTimer(self.hwnd, 11); }
        let off = (self.lyr.off * self.s).round() / self.s; // whole pixels: each line's cached image is reused
        // close greys (sung, the next line a step brighter, the one after, further on) so each step up to white is small
        // (plain lyrics, without times: every line the same, none lit)
        let plain = self.lyrics.as_ref().is_some_and(|l| l.1.iter().all(|x| x.0 < 0.0));
        let role = |i: usize, c: usize| if plain { 0xa8a8a8 } else if i == c { T1 } else if i < c { 0x6a6a6a } else if i == c + 1 { 0xa8a8a8 } else if i == c + 2 { 0x8e8e8e } else { 0x7a7a7a };
        let prev = self.lyr.prev.unwrap_or(ci);
        // the pane's title first; then the lines, cut at the pane's top and bottom as they slide
        self.flush(texts);
        let mut lt = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let (y, h) = (y0 + self.lyr.tops[i] - off, self.lyr.hs[i]);
            if y + h + 3.0 < y0 { continue; }
            if y > bottom { break; }
            let (ht, hb) = ((y - 1.0).max(y0), (y + h + 7.0).min(bottom));
            if hb > ht { self.hit((lx, ht, rx - lx, hb - ht), Click::Lyric(i as u32)); }
            lt.push(Text { s: w16(line), font: F_LYRIC_C, r: (lx, y + 3.0, rx, y + 3.0 + h), color: mix(role(i, ci), role(i, prev), p), right: false, spacing: false });
        }
        let clip = self.text_clip.replace((y0, bottom));
        self.flush(&mut lt);
        self.text_clip = clip;
    }

    /// What plays next: virtualized (a shuffled library is millions of rows), double-click jumps there. A row held (or
    /// dragged) lifts off the list with a grip on its left and follows the pointer; the others make room where it'd go.
    unsafe fn side_queue(&mut self, texts: &mut Vec<Text>, lx: f32, rx: f32, hy: f32, y0: f32, bottom: f32) {
        let n = self.queue.len().saturating_sub(self.qi + 1);
        // the total length is summed only for short queues (it would mean reading millions of rows otherwise)
        let total = if n <= 2000 { Some((self.qi + 1..self.queue.len()).filter_map(|i| self.queue.get(i)).map(|t| self.lib.track(t).secs).sum::<f32>()) } else { None };
        let label = match total { Some(t) => format!("{} · {}", thousands(n), fmt_long(t)), None => thousands(n) };
        texts.push(Text { s: w16(&label), font: F_BODY, r: (lx + 100.0, hy, rx, hy + 20.0), color: T2, right: true, spacing: false });
        if n == 0 { texts.push(Text { s: w16("Nothing queued."), font: F_BODY, r: (lx, y0, rx, y0 + 22.0), color: T2, right: false, spacing: false }); return; }
        let h = bottom - y0;
        let step = self.fx(Q_ROW);
        self.scroller(Region::Side, self.side_x(), y0, SIDE_W, h, n as Fx * step + self.fx(20.0));
        let v = grid::View { top: y0, bottom, pos: self.pos[Region::Side as usize], s: self.s };
        let (a, b) = v.span(0.0);
        let first = a.div_euclid(step).clamp(0, n as Fx) as u64;
        let last = (b.div_euclid(step) + 1).clamp(0, n as Fx) as u64;
        let held = self.queue_held(n);
        for slot in first..last {
            let y = v.y(slot as Fx * step);
            if !v.inside(y, y + Q_ROW) { continue; }
            // with a row held: its gap, and the rest in order around it
            let k = match held {
                Some((_, to)) if slot == to => { self.rrect(lx - 12.0, y + 1.0, rx + 10.0, y + Q_ROW - 1.0, 6.0, 0x1a1a1a, 255); continue; }
                Some((from, to)) => { let j = if slot < to { slot } else { slot - 1 }; if j < from { j } else { j + 1 } }
                None => slot,
            };
            let qi = self.qi + 1 + k;
            let Some(t) = self.queue.get(qi) else { continue };
            let tr = self.lib.track(t);
            self.hit((lx, y, rx - lx, Q_ROW), Click::QueueRow(qi));
            texts.push(Text { s: w16(&tr.title), font: F_BODY, r: (lx, y, rx - 50.0, y + Q_ROW), color: T1, right: false, spacing: false });
            texts.push(Text { s: w16(&fmt_time(tr.secs)), font: F_BODY, r: (rx - 46.0, y, rx, y + Q_ROW), color: T2, right: true, spacing: false });
        }
        if let Some((from, _)) = held { self.queue_card(texts, lx, rx, from); }
    }

    /// The held row, lifted under the pointer (kept inside the list): a raised surface with a soft shadow, the grip on
    /// its left.
    unsafe fn queue_card(&mut self, texts: &mut Vec<Text>, lx: f32, rx: f32, from: u64) {
        let (Some(t), Some(y)) = (self.queue.get(self.qi + 1 + from), self.qdrag.as_ref().map(|d| self.queue_card_y(d))) else { return };
        let (l, r) = (lx - 12.0, rx + 10.0);
        self.flush(texts); // the rows' names go under it
        for k in (1..=3).rev() {
            let e = k as f32 * 2.5;
            self.rrect(l - e * 0.5, y - e * 0.3 + 3.0, r + e * 0.5, y + Q_ROW + e + 2.0, 6.0 + e, 0x000000, 34);
        }
        self.rrect(l, y, r, y + Q_ROW, 6.0, 0x2a2a2a, 255);
        self.icon(&self.ic.grip, lx - 7.0, y + (Q_ROW - 16.0) / 2.0, 16.0, T2);
        let tr = self.lib.track(t);
        texts.push(Text { s: w16(&tr.title), font: F_BODY, r: (lx + 16.0, y, rx - 50.0, y + Q_ROW), color: T1, right: false, spacing: false });
        texts.push(Text { s: w16(&fmt_time(tr.secs)), font: F_BODY, r: (rx - 46.0, y, rx, y + Q_ROW), color: T2, right: true, spacing: false });
    }
    /// Up next's list: from under its title to the play bar.
    fn queue_span(&self) -> (f32, f32) { (TOP + 20.0 + 20.0 + 12.0, self.h - BAR) }
    /// The held row's top: under the pointer where it was taken, kept in the list (its shadow off the play bar).
    fn queue_card_y(&self, d: &QDrag) -> f32 {
        let (top, bottom) = self.queue_span();
        (d.y - d.grab).clamp(top, (bottom - Q_ROW - 10.0).max(top))
    }
    /// The row being moved and the place it would go (rows after the playing track), while it's lifted.
    fn queue_held(&self, n: u64) -> Option<(u64, u64)> {
        let d = self.qdrag.as_ref().filter(|d| d.lifted && d.qi == self.qi && self.drag == Some(Drag::Queue))?;
        (d.from < n).then(|| (d.from, d.to.min(n - 1)))
    }
    /// A press on an Up next row: held a moment (Q_HOLD_TIMER) or moved, it lifts to be moved.
    pub(crate) fn queue_press(&mut self, qi: u64, x: f32, y: f32) {
        let Some(top) = self.hits.iter().rev().find(|h| h.1 == Click::QueueRow(qi)).map(|h| h.0.1) else { return };
        let Some(from) = qi.checked_sub(self.qi + 1) else { return };
        self.qdrag = Some(QDrag { from, to: from, x0: x, y0: y, y, grab: y - top, qi: self.qi, lifted: false });
        self.drag = Some(Drag::Queue);
        unsafe { SetTimer(self.hwnd, Q_HOLD_TIMER, Q_HOLD_MS, None); }
    }
    /// The row was held long enough: it lifts where it is. True when the frame must be redrawn.
    pub(crate) fn queue_lift(&mut self) -> bool {
        if self.drag != Some(Drag::Queue) { return false; }
        match &mut self.qdrag { Some(d) if !d.lifted => { d.lifted = true; true } _ => false }
    }
    /// The pointer moved with a row held: past a few DIPs it lifts; the place under the row's middle is where it'd go.
    /// Near the list's ends it scrolls.
    pub(crate) fn queue_drag_to(&mut self, x: f32, y: f32) {
        let Some(d) = &mut self.qdrag else { return };
        d.y = y;
        if !d.lifted {
            if (x - d.x0).hypot(y - d.y0) < 4.0 { return; }
            d.lifted = true;
        }
        let (top, bottom) = self.queue_span();
        if y < top + 16.0 { self.wheel(Region::Side, 0.25); } else if y > bottom - 16.0 { self.wheel(Region::Side, -0.25); }
        let n = self.queue.len().saturating_sub(self.qi + 1);
        let Some(card) = self.qdrag.as_ref().map(|d| self.queue_card_y(d)) else { return };
        let at = self.pos[Region::Side as usize] + self.fx(card + Q_ROW / 2.0 - top);
        let to = at.div_euclid(self.fx(Q_ROW)).clamp(0, n.saturating_sub(1) as Fx) as u64;
        if let Some(d) = &mut self.qdrag { d.to = to; }
    }
    /// The button went up: a lifted row moves to its new place (what plays next changes with it).
    pub(crate) fn queue_drop(&mut self) {
        unsafe { let _ = KillTimer(self.hwnd, Q_HOLD_TIMER); }
        let Some(d) = self.qdrag.take() else { return };
        let far = d.from.max(d.to);
        if !d.lifted || d.to == d.from || d.qi != self.qi || self.qi + 1 + far >= self.queue.len() { return; }
        let mut v = self.queue_vec(far + 1000);
        let base = self.qi as usize + 1; // (a shuffled library made a list starts at the playing track)
        let t = v.remove(base + d.from as usize);
        v.insert(base + d.to as usize, t);
        self.queue = Queue::List(v);
        if self.gen != 0 { self.send_next(); }
    }

    unsafe fn toggle(&mut self, x: f32, y: f32, on: bool, id: u8) {
        self.rrect(x, y, x + 34.0, y + 18.0, 9.0, if on { 0x5a5a5a } else { 0x2c2c2c }, 255);
        let kx = if on { x + 19.0 } else { x + 3.0 };
        self.rrect(kx, y + 3.0, kx + 12.0, y + 15.0, 6.0, if on { 0xf0f0f0 } else { 0x8a8a8a }, 255);
        self.hit((x - 4.0, y - 8.0, 42.0, 34.0), Click::Toggle(id));
    }

    /// Settings: the pages' tabs across the top and the page chosen under them, scrolled by `scroll` (DIPs). Returns
    /// where the page ends.
    pub(crate) unsafe fn settings_view(&mut self, texts: &mut Vec<Text>, page: usize, scroll: f32) -> f32 {
        let w = self.w;
        let bottom = self.settings_page(texts, page, 32.0, w - 32.0, 56.0 - scroll);
        self.flush(texts);
        // the tabs over the page (it scrolls under them); the page shown lit and underlined
        self.rect(0.0, 0.0, w, 44.0, PAGE);
        self.rect(24.0, 44.0, w - 24.0, 45.0, 0x262626);
        let mut x = 24.0;
        for (k, name) in SET_PAGES.iter().enumerate() {
            let label = w16(&name.to_uppercase());
            let tw = self.text_w(&label, F_TAB);
            texts.push(Text { s: label, font: F_TAB, r: (x + 8.0, 0.0, x + tw + 24.0, 44.0), color: if k == page { T1 } else { T3 }, right: false, spacing: true });
            if k == page { self.rect(x + 8.0, 42.0, x + 8.0 + tw, 44.0, T1); }
            self.hit((x, 0.0, tw + 16.0, 44.0), Click::SetPage(k as u8));
            x += tw + 22.0;
        }
        self.flush(texts);
        bottom + scroll
    }

    /// One page of Settings from y0 (DIPs). Returns where it ends.
    unsafe fn settings_page(&mut self, texts: &mut Vec<Text>, page: usize, lx: f32, rx: f32, y0: f32) -> f32 {
        let mut y = y0 - 14.0;
        let section = |texts: &mut Vec<Text>, y: &mut f32, name: &str| {
            *y += 22.0;
            texts.push(Text { s: w16(&name.to_uppercase()), font: F_CAPS, r: (lx, *y, rx, *y + 16.0), color: T3, right: false, spacing: true });
            *y += 16.0 + 6.0;
        };
        // a row: label (with an optional note under it), then a control on the right
        let label = |texts: &mut Vec<Text>, y: f32, a: &str, note: &str| -> f32 {
            if note.is_empty() {
                texts.push(Text { s: w16(a), font: F_BODY, r: (lx, y, rx - 110.0, y + 34.0), color: T1, right: false, spacing: false });
                34.0
            } else {
                texts.push(Text { s: w16(a), font: F_BODY, r: (lx, y + 2.0, rx - 50.0, y + 22.0), color: T1, right: false, spacing: false });
                texts.push(Text { s: w16(note), font: F_SMALL12, r: (lx, y + 21.0, rx - 50.0, y + 38.0), color: T3, right: false, spacing: false });
                42.0
            }
        };
        match page {
            0 => {
                section(texts, &mut y, "Music folders");
                let scanning = self.scan_prog.is_some();
                let folders = self.prefs.folders.clone();
                for (i, f) in folders.iter().enumerate() {
                    let rw = self.text_w(&w16("Remove"), F_SMALL);
                    texts.push(Text { s: w16(f), font: F_BODY, r: (lx, y, rx - rw - 24.0, y + 32.0), color: T1, right: false, spacing: false });
                    if folders.len() > 1 && !scanning {
                        texts.push(Text { s: w16("Remove"), font: F_SMALL, r: (rx - rw - 2.0, y, rx + 2.0, y + 32.0), color: T2, right: true, spacing: false });
                        self.hit((rx - rw - 8.0, y + 4.0, rw + 12.0, 24.0), Click::RemoveFolder(i as u8));
                    }
                    y += 32.0;
                }
                if folders.is_empty() { texts.push(Text { s: w16("No music folders yet."), font: F_BODY, r: (lx, y, rx, y + 32.0), color: T3, right: false, spacing: false }); y += 32.0; }
                y += 6.0;
                let x = self.button(texts, lx, y, "Add folder…", if scanning { None } else { Some(Click::AddFolder) });
                self.button(texts, x + 10.0, y, if scanning { "Scanning…" } else { "Rescan" }, if scanning { None } else { Some(Click::Rescan) });
                y += 40.0;
                // what the library holds, or how far a scan has come
                let status = self.scan_status().unwrap_or_else(|| format!("{} albums · {} tracks · {:.1} GB", thousands(self.lib.n_albums as usize), thousands(self.lib.n_tracks as usize), self.lib.size as f64 / 1e9));
                texts.push(Text { s: w16(&status), font: F_BODY, r: (lx, y, rx, y + 26.0), color: T2, right: false, spacing: false });
                y += 26.0;
                if !scanning && !self.scan_msg.is_empty() { let m = self.scan_msg.clone(); texts.push(Text { s: w16(&m), font: F_SMALL12, r: (lx, y, rx, y + 22.0), color: T3, right: false, spacing: false }); y += 22.0; }
            }
            1 => {
                section(texts, &mut y, "Playback");
                label(texts, y, "Gapless playback", ""); self.toggle(rx - 34.0, y + 8.0, self.prefs.gapless, 0); y += 34.0;
                label(texts, y, "ReplayGain", "");
                self.pick(texts, rx, y, REPLAY[self.prefs.replay], 0); y += 34.0;
            }
            2 => {
                section(texts, &mut y, "Audio output");
                let status = self.au.sh.status.lock().unwrap().clone();
                let hh = label(texts, y, "Device", &status);
                let name = self.device_name();
                self.pick(texts, rx, y + (hh - 34.0) / 2.0, &name, 1); y += hh;
                let hh = label(texts, y, "Exclusive mode", "Bit-perfect to the DAC; other apps go silent");
                self.toggle(rx - 34.0, y + hh / 2.0 - 9.0, self.prefs.exclusive, 2); y += hh;
                // more devices playing the same music (each its own stream, kept in time with the main one)
                section(texts, &mut y, "Also play on");
                texts.push(Text { s: w16("The same music at the same time as the main device"), font: F_SMALL12, r: (lx, y - 4.0, rx, y + 14.0), color: T3, right: false, spacing: false });
                y += 18.0;
                let devs = self.au.sh.devices.lock().unwrap().clone();
                let main = Some(self.au.sh.main_id.lock().unwrap().clone()).filter(|m| !m.is_empty()).or_else(|| self.prefs.device.clone());
                let mut any = false;
                for (i, (id, name)) in devs.iter().enumerate() {
                    if main.as_ref() == Some(id) { continue; }
                    any = true;
                    let on = self.prefs.also.contains(id);
                    self.radio(lx, y + 8.0, on);
                    texts.push(Text { s: w16(name), font: F_BODY, r: (lx + 30.0, y, rx, y + 34.0), color: if on { T1 } else { T2 }, right: false, spacing: false });
                    self.hit((lx - 6.0, y, rx - lx + 12.0, 34.0), Click::Also(i as u8));
                    y += 34.0;
                }
                if !any { texts.push(Text { s: w16("No other output devices."), font: F_BODY, r: (lx, y, rx, y + 34.0), color: T3, right: false, spacing: false }); y += 34.0; }
            }
            3 => {
                section(texts, &mut y, "Appearance");
                label(texts, y, "Background", "");
                self.pick(texts, rx, y, BACKGROUNDS[self.prefs.bg as usize % 3], 2); y += 34.0;
                if self.prefs.bg == 2 {
                    let name = std::path::Path::new(&self.prefs.bg_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let bw = self.text_w(&w16("Choose picture…"), F_BODY) + 24.0;
                    texts.push(Text { s: w16(&name), font: F_BODY, r: (lx, y + 2.0, rx - bw - 16.0, y + 32.0), color: T2, right: false, spacing: false });
                    self.button(texts, rx - bw, y + 2.0, "Choose picture…", Some(Click::ChooseBg));
                    y += 40.0;
                }
            }
            4 => {
                section(texts, &mut y, "Sharing");
                let hh = label(texts, y, "Show what's playing in Discord", "Covers are found through Apple's iTunes search");
                self.toggle(rx - 34.0, y + hh / 2.0 - 9.0, self.prefs.discord, 3); y += hh;
                // songs dragged into these apps go as small copies (share.rs)
                y += 6.0;
                texts.push(Text { s: w16("Small copies for these apps"), font: F_BODY, r: (lx, y + 2.0, rx, y + 22.0), color: T1, right: false, spacing: false });
                texts.push(Text { s: w16("Songs dragged into them go as Opus under 10 MB; anywhere else gets the original file"), font: F_SMALL12, r: (lx, y + 21.0, rx, y + 38.0), color: T3, right: false, spacing: false });
                y += 46.0;
                let apps = self.prefs.share.clone();
                let rw = self.text_w(&w16("Remove"), F_SMALL);
                for (i, a) in apps.iter().enumerate() {
                    texts.push(Text { s: w16(&a.name), font: F_BODY, r: (lx, y, rx - 34.0 - rw - 30.0, y + 32.0), color: if a.on { T1 } else { T2 }, right: false, spacing: false });
                    texts.push(Text { s: w16("Remove"), font: F_SMALL, r: (rx - 34.0 - 18.0 - rw, y, rx - 34.0 - 18.0, y + 32.0), color: T2, right: true, spacing: false });
                    self.hit((rx - 34.0 - 24.0 - rw, y + 4.0, rw + 12.0, 24.0), Click::RemoveShare(i as u8));
                    self.toggle(rx - 34.0, y + 7.0, a.on, 16 + i.min(200) as u8);
                    y += 32.0;
                }
                if apps.is_empty() { texts.push(Text { s: w16("No apps: every drag gives the original files."), font: F_BODY, r: (lx, y, rx, y + 32.0), color: T3, right: false, spacing: false }); y += 32.0; }
                y += 6.0;
                self.button(texts, lx, y, "Add app…", Some(Click::Pick(3)));
                y += 40.0;
            }
            _ => {
                section(texts, &mut y, "About");
                texts.push(Text { s: w16(concat!("Grovr ", env!("CARGO_PKG_VERSION"))), font: F_BODY, r: (lx, y, rx, y + 26.0), color: T1, right: false, spacing: false });
                texts.push(Text { s: w16("A music player for Windows, drawn on the CPU"), font: F_SMALL12, r: (lx, y + 24.0, rx, y + 42.0), color: T3, right: false, spacing: false });
                texts.push(Text { s: w16("github.com/ezicirakoYT/grovr"), font: F_SMALL12, r: (lx, y + 42.0, rx, y + 60.0), color: T3, right: false, spacing: false });
                y += 64.0;
            }
        }
        y
    }
    /// A choice that's on or off among others: a ring, with a dot in it when on.
    unsafe fn radio(&mut self, x: f32, y: f32, on: bool) {
        self.rrect(x, y, x + 18.0, y + 18.0, 9.0, if on { T1 } else { 0x5a5a5a }, 255);
        self.rrect(x + 1.5, y + 1.5, x + 16.5, y + 16.5, 7.5, PAGE, 255);
        if on { self.rrect(x + 5.0, y + 5.0, x + 13.0, y + 13.0, 4.0, T1, 255); }
    }
    /// How far a running scan has come (None: no scan running).
    pub(crate) fn scan_status(&self) -> Option<String> {
        let p = self.scan_prog.as_ref()?;
        let (ph, d, t) = (p.phase.load(std::sync::atomic::Ordering::Relaxed), p.done.load(std::sync::atomic::Ordering::Relaxed), p.total.load(std::sync::atomic::Ordering::Relaxed));
        Some(match ph { 2 => format!("Reading tags · {} of {}", thousands(d as usize), thousands(t as usize)), 3 => format!("Finding covers · {} of {}", thousands(d as usize), thousands(t as usize)), 4 => "Writing the library…".into(), _ => "Looking for music…".into() })
    }
    /// A plain button (the Rescan button's look) with its left edge at x; returns its right edge.
    pub(crate) unsafe fn button(&mut self, texts: &mut Vec<Text>, x: f32, y: f32, label: &str, click: Option<Click>) -> f32 {
        let s = w16(label);
        let tw = self.text_w(&s, F_BODY);
        let bw = tw + 24.0;
        self.rrect(x, y, x + bw, y + 30.0, 5.0, 0x242424, 255);
        texts.push(Text { s, font: F_BODY, r: (x, y, x + bw, y + 30.0), color: if click.is_some() { T1 } else { T3 }, right: false, spacing: false }.centered(tw));
        if let Some(c) = click { self.hit((x, y, bw, 30.0), c); }
        x + bw
    }

    // ---------- the right-click menu

    /// How far below a menu its shadow reaches.
    pub(crate) const CTX_SHADOW: f32 = 16.0;
    fn ctx_rows(&self) -> Option<(f32, f32, Vec<(usize, f32)>, f32)> {
        let m = self.ctx.as_ref()?;
        let mut rows = Vec::new();
        let mut y = 6.0;
        for (i, (_, a)) in m.items.iter().enumerate() {
            // gaps between playing, going and changing
            if *a == Act::Album || (*a == Act::Artist && m.whole) || matches!(a, Act::Unlist | Act::Rename | Act::Tags) { y += 7.0; }
            rows.push((i, y));
            y += ITEM_H;
        }
        let hh = y + 6.0;
        let x = m.x.min(self.w - CTX_W - 6.0);
        // above the play bar, its shadow too (the bar redraws itself while music plays and would paint over it):
        // a menu that would reach it opens upward from where it was asked for
        let lim = self.h - BAR - Self::CTX_SHADOW;
        let y0 = if m.y + hh > lim { (m.y.min(lim) - hh).max(TOP) } else { m.y };
        Some((x, y0, rows, hh))
    }
    pub(crate) fn ctx_item_at(&self, x: f32, y: f32) -> Option<usize> {
        let (mx, my, rows, _) = self.ctx_rows()?;
        if let Some(j) = self.pl_sub_at(mx, my, &rows, x, y) { return Some(playlists::SUB + j); }
        if let Some((sx, sy, n)) = self.find_sub_geo(mx, my, &rows) { if (sx + 6.0..sx + FIND_W - 6.0).contains(&x) { if let Some(j) = (0..n).find(|&j| (sy + 6.0 + j as f32 * ITEM_H..sy + 6.0 + (j + 1) as f32 * ITEM_H).contains(&y)) { return Some(FIND_SUB + j); } } }
        if !(mx + 6.0..mx + CTX_W - 6.0).contains(&x) { return None; }
        rows.into_iter().find_map(|(i, ry)| (y >= my + ry && y < my + ry + ITEM_H).then_some(i))
    }
    pub(crate) unsafe fn draw_ctx(&mut self, texts: &mut Vec<Text>) {
        let Some((x, y, rows, hh)) = self.ctx_rows() else { return };
        self.hit((0.0, 0.0, self.w, self.h), Click::Block); // a click anywhere else closes it
        for k in (1..=4).rev() {
            let e = k as f32 * 3.0;
            self.rrect(x - e * 0.5, y - e * 0.3 + 6.0, x + CTX_W + e * 0.5, y + hh + e + 4.0, 7.0 + e, 0x000000, 26);
        }
        self.rrect(x, y, x + CTX_W, y + hh, 7.0, 0x1d1d1d, 255);
        let names: Vec<&'static str> = self.ctx.as_ref().map(|m| m.items.iter().map(|i| i.0).collect()).unwrap_or_default();
        for &(i, ry) in &rows {
            let iy = y + ry;
            if self.hot == Hot::Ctx(i) { self.rrect(x + 6.0, iy, x + CTX_W - 6.0, iy + ITEM_H, 5.0, 0x2a2a2a, 255); }
            texts.push(Text { s: w16(names[i]), font: F_BODY, r: (x + 18.0, iy, x + CTX_W - 18.0, iy + ITEM_H), color: T1, right: false, spacing: false });
            self.hit((x + 6.0, iy, CTX_W - 12.0, ITEM_H), Click::CtxItem(i));
        }
        self.draw_pl_sub(texts, x, y, &rows);
        self.draw_find_sub(texts, x, y, &rows);
    }
    /// The Find online submenu's place: beside its item (left of the menu when there's no room on the right), and its
    /// row count; None while it's shut.
    fn find_sub_geo(&self, mx: f32, my: f32, rows: &[(usize, f32)]) -> Option<(f32, f32, usize)> {
        if !self.find_sub { return None; }
        let fi = self.ctx.as_ref()?.items.iter().position(|i| i.1 == Act::FindOnline)?;
        let ry = rows.iter().find(|r| r.0 == fi)?.1;
        let hh = 12.0 + FIND_ACTS.len() as f32 * ITEM_H;
        let x = if mx + CTX_W - 2.0 + FIND_W <= self.w - 6.0 { mx + CTX_W - 2.0 } else { (mx - FIND_W + 2.0).max(6.0) };
        let y = (my + ry - 6.0).min(self.h - BAR - Self::CTX_SHADOW - hh).max(TOP);
        Some((x, y, FIND_ACTS.len()))
    }
    /// The arrow on "Find online" and, while it's open (hovering it opens it, another of the menu's items shuts it),
    /// its submenu: cover, lyrics, tags.
    unsafe fn draw_find_sub(&mut self, texts: &mut Vec<Text>, mx: f32, my: f32, rows: &[(usize, f32)]) {
        let Some(fi) = self.ctx.as_ref().and_then(|m| m.items.iter().position(|i| i.1 == Act::FindOnline)) else { return };
        if let Hot::Ctx(h) = self.hot { if h == fi { self.find_sub = true; } else if h < playlists::SUB { self.find_sub = false; } }
        let Some(&(_, ry)) = rows.iter().find(|r| r.0 == fi) else { return };
        if self.find_sub && self.hot != Hot::Ctx(fi) { self.rrect(mx + 6.0, my + ry, mx + CTX_W - 6.0, my + ry + ITEM_H, 5.0, 0x2a2a2a, 255); }
        self.icon(&playlists::ics().more, mx + CTX_W - 26.0, my + ry + 11.0, 10.0, T2);
        self.flush(texts); // the menu's names first: the submenu may lie over its edge
        let Some((x, y, n)) = self.find_sub_geo(mx, my, rows) else { return };
        let hh = 12.0 + n as f32 * ITEM_H;
        for k in (1..=4).rev() { let e = k as f32 * 3.0; self.rrect(x - e * 0.5, y - e * 0.3 + 6.0, x + FIND_W + e * 0.5, y + hh + e + 4.0, 7.0 + e, 0x000000, 26); }
        self.rrect(x, y, x + FIND_W, y + hh, 7.0, 0x1d1d1d, 255);
        for (j, (name, _)) in FIND_ACTS.iter().enumerate() {
            let iy = y + 6.0 + j as f32 * ITEM_H;
            if self.hot == Hot::Ctx(FIND_SUB + j) { self.rrect(x + 6.0, iy, x + FIND_W - 6.0, iy + ITEM_H, 5.0, 0x2a2a2a, 255); }
            texts.push(Text { s: w16(name), font: F_BODY, r: (x + 18.0, iy, x + FIND_W - 18.0, iy + ITEM_H), color: T1, right: false, spacing: false });
            self.hit((x + 6.0, iy, FIND_W - 12.0, ITEM_H), Click::CtxItem(FIND_SUB + j));
        }
    }

    /// A value with its dropdown ("Album ⌄"): a click lists the choices under it.
    unsafe fn pick(&mut self, texts: &mut Vec<Text>, rx: f32, y: f32, v: &str, id: u8) {
        let s = w16(v);
        let tw = self.text_w(&s, F_BODY);
        self.icon(&self.ic.chevron, rx - 10.0, y + 13.0, 10.0, T2);
        texts.push(Text { s, font: F_BODY, r: (rx - 16.0 - tw - 4.0, y, rx - 16.0, y + 34.0), color: T1, right: true, spacing: false });
        self.hit((rx - 16.0 - tw - 10.0, y + 4.0, tw + 26.0, 26.0), Click::Pick(id));
    }

    /// Ten bands, ±12 dB, dragged up and down; dimmed while the equalizer is off.
    pub(crate) fn eq_span(&self) -> Option<(f32, f32)> {
        (self.pane == Some(Pane::Eq)).then(|| { let y = TOP + 20.0 + 20.0 + 12.0 + 34.0 + 14.0; (y + 18.0, y + 190.0 - 18.0) })
    }
    unsafe fn side_eq(&mut self, texts: &mut Vec<Text>, lx: f32, rx: f32, y0: f32) {
        let mut y = y0;
        texts.push(Text { s: w16("Enabled"), font: F_BODY, r: (lx, y, rx - 50.0, y + 34.0), color: T1, right: false, spacing: false });
        self.toggle(rx - 34.0, y + 8.0, self.eq_on, 99);
        if let Some(h) = self.hits.last_mut() { h.1 = Click::EqOn; }
        y += 34.0 + 14.0;
        let (t, b) = self.eq_span().unwrap_or((y + 18.0, y + 172.0));
        let on = self.eq_on;
        let dim = |c: u32| if on { c } else { mix(c, 0x131313, 0.45) };
        let colw = (rx - lx) / 10.0;
        for (i, band) in BANDS.iter().enumerate() {
            let cx = lx + colw * (i as f32 + 0.5);
            let v = self.eq[i] as f32;
            texts.push(Text { s: w16(&format!("{}{}", if v > 0.0 { "+" } else { "" }, v)), font: F_TINY, r: (cx - 20.0, y, cx + 20.0, y + 14.0), color: dim(T3), right: false, spacing: false }.centered(self.text_w(&w16(&format!("{}{}", if v > 0.0 { "+" } else { "" }, v)), F_TINY)));
            self.rrect(cx - 2.0, t, cx + 2.0, b, 2.0, dim(0x2c2c2c), 255);
            self.rect(cx - 6.0, (t + b) / 2.0, cx + 6.0, (t + b) / 2.0 + 1.0, dim(0x3a3a3a));
            let ky = t + (b - t) * (0.5 - v / 24.0);
            self.rrect(cx - 7.0, ky - 7.0, cx + 7.0, ky + 7.0, 7.0, dim(0xd6d6d6), 255);
            self.rrect(cx - 5.0, ky - 5.0, cx + 5.0, ky + 5.0, 5.0, 0x161616, 255);
            texts.push(Text { s: w16(band), font: F_TINY, r: (cx - 20.0, b + 4.0, cx + 20.0, b + 18.0), color: dim(T3), right: false, spacing: false }.centered(self.text_w(&w16(band), F_TINY)));
            self.hit((cx - colw / 2.0, t - 10.0, colw, b - t + 20.0), Click::EqBand(i as u8));
        }
        y = b + 30.0;
        let bw = self.text_w(&w16("Reset"), F_BODY) + 24.0;
        self.rrect(rx - bw, y + 2.0, rx, y + 32.0, 5.0, 0x242424, 255);
        texts.push(Text { s: w16("Reset"), font: F_BODY, r: (rx - bw, y + 2.0, rx, y + 32.0), color: T1, right: false, spacing: false }.centered(self.text_w(&w16("Reset"), F_BODY)));
        self.hit((rx - bw, y + 2.0, bw, 30.0), Click::EqReset);
    }

    // ---------- dropdowns

    /// Opens a dropdown under its control (drawn there on the next frame of its window).
    pub(crate) fn open_drop(&mut self, id: Click, items: Vec<String>, vals: Vec<String>, cur: usize, settings: bool) {
        self.menu = false;
        self.ctx = None;
        self.hot = Hot::None;
        self.drop = Some(DropList { id, items, vals, cur, x: 0.0, y: 0.0, w: 0.0, hot: None, settings });
    }
    /// One of Settings' choices: 0 ReplayGain, 1 the output device, 2 the background.
    pub(crate) fn open_pick(&mut self, k: u8) {
        let (items, vals, cur) = match k {
            0 => (REPLAY.iter().map(|s| s.to_string()).collect(), Vec::new(), self.prefs.replay),
            1 => {
                // the system's default first, then every device by name
                let devs = self.au.sh.devices.lock().unwrap().clone();
                let cur = self.prefs.device.as_ref().and_then(|d| devs.iter().position(|x| &x.0 == d)).map_or(0, |i| i + 1);
                let items = std::iter::once("System default".to_string()).chain(devs.iter().map(|d| d.1.clone())).collect();
                (items, std::iter::once(String::new()).chain(devs.into_iter().map(|d| d.0)).collect(), cur)
            }
            2 => (BACKGROUNDS.iter().map(|s| s.to_string()).collect(), Vec::new(), self.prefs.bg as usize % 3),
            // an app to send small copies to: the ones with a window open now
            _ => {
                let have: Vec<String> = self.prefs.share.iter().map(|a| a.exe.clone()).collect();
                let run = crate::share::running(&have);
                if run.is_empty() { (vec!["Open the app first, then add it here".to_string()], vec![String::new()], usize::MAX) }
                else { (run.iter().map(|r| r.1.clone()).collect(), run.into_iter().map(|r| r.0).collect(), usize::MAX) }
            }
        };
        self.open_drop(Click::Pick(k), items, vals, cur, true);
    }
    /// A choice taken: the list closes and its control takes the value. Returns a dialog Settings has to open (a
    /// picture for a background without one yet).
    pub(crate) fn drop_pick(&mut self, i: usize) -> Option<setwin::SetAct> {
        let d = self.drop.take()?;
        self.hot = Hot::None;
        if i >= d.items.len() { return None; }
        match d.id {
            Click::Sort => { if i != self.sort { self.sort = i; self.apply_query(); self.jump(Region::Main, 0); } }
            Click::Pick(0) => self.prefs.replay = i,
            Click::Pick(1) => self.prefs.device = d.vals.get(i).filter(|v| !v.is_empty()).cloned(),
            Click::Pick(2) => {
                self.prefs.bg = i as u8;
                if i == 2 && self.prefs.bg_path.is_empty() { return Some(setwin::SetAct::PickPicture); }
            }
            Click::Pick(3) => { if let Some(exe) = d.vals.get(i).filter(|v| !v.is_empty()) { self.prefs.share.push(crate::share::App { exe: exe.clone(), name: d.items[i].clone(), on: true }); } }
            _ => {}
        }
        if d.settings { self.save_session(); }
        None
    }
    /// The open dropdown's row under the pointer.
    pub(crate) fn drop_item_at(&self, x: f32, y: f32) -> Option<usize> {
        let d = self.drop.as_ref()?;
        if !(d.x + 6.0..d.x + d.w - 6.0).contains(&x) || y < d.y + 6.0 { return None; }
        let i = ((y - d.y - 6.0) / ITEM_H) as usize;
        (i < d.items.len()).then_some(i)
    }
    /// A key while a dropdown is open: the arrows, Home and End move along it, Enter and Space take the row they're
    /// on (or keep the chosen one), Esc and Tab close it. None: a key it doesn't use. Some(a dialog Settings opens).
    pub(crate) fn drop_key(&mut self, vk: u16) -> Option<Option<setwin::SetAct>> {
        let d = self.drop.as_ref()?;
        let (last, settings) = (d.items.len().saturating_sub(1), d.settings);
        let at = (if settings { d.hot } else if let Hot::Drop(i) = self.hot { Some(i) } else { None }).unwrap_or(d.cur);
        let to = match VIRTUAL_KEY(vk) {
            VK_UP => at.saturating_sub(1),
            VK_DOWN => (at + 1).min(last),
            VK_HOME => 0,
            VK_END => last,
            VK_RETURN | VK_SPACE => return Some(self.drop_pick(at)),
            VK_ESCAPE | VK_TAB => { self.drop = None; self.hot = Hot::None; return Some(None); }
            _ => return None,
        };
        if settings { if let Some(d) = &mut self.drop { d.hot = Some(to); } } else { self.hot = Hot::Drop(to); }
        Some(None)
    }
    /// The open dropdown, under its control (over it when there's no room below), right edges lined up: the right-click
    /// menu's surface, the chosen choice checked. Drawn after its window's own hits (it finds its control among them).
    pub(crate) unsafe fn draw_drop(&mut self, texts: &mut Vec<Text>) {
        let Some(d) = &self.drop else { return };
        let (id, settings, cur) = (d.id, d.settings, d.cur);
        let hot = if settings { d.hot } else if let Hot::Drop(i) = self.hot { Some(i) } else { None };
        let names: Vec<Vec<u16>> = d.items.iter().map(|s| w16(s)).collect();
        // the control's place this frame (the window may have changed size since it opened)
        let Some(r) = self.hits.iter().rev().find(|h| h.1 == id).map(|h| h.0) else { self.drop = None; return };
        let tw = names.iter().map(|s| self.text_w(s, F_BODY)).fold(0.0f32, f32::max);
        let hh = 6.0 + names.len() as f32 * ITEM_H + 6.0;
        let w = (tw + DROP_TEXT + 18.0).max(r.2).min(DROP_MAX).min(self.w - 12.0);
        let x = (r.0 + r.2 - w).min(self.w - 6.0 - w).max(6.0);
        // above the play bar and its shadow in the player (see ctx_rows); inside the settings window
        let (lo, hi) = if settings { (6.0, self.h - 6.0) } else { (TOP, self.h - BAR - Self::CTX_SHADOW) };
        let below = r.1 + r.3 + 6.0;
        let y = if below + hh > hi { (r.1 - 6.0 - hh).max(lo) } else { below };
        if let Some(d) = &mut self.drop { d.x = x; d.y = y; d.w = w; }
        self.hit((0.0, 0.0, self.w, self.h), Click::Block); // a click anywhere else closes it
        for k in (1..=4).rev() {
            let e = k as f32 * 3.0;
            self.rrect(x - e * 0.5, y - e * 0.3 + 6.0, x + w + e * 0.5, y + hh + e + 4.0, 7.0 + e, 0x000000, 26);
        }
        self.rrect(x, y, x + w, y + hh, 7.0, 0x1d1d1d, 255);
        for (i, s) in names.into_iter().enumerate() {
            let iy = y + 6.0 + i as f32 * ITEM_H;
            if hot == Some(i) { self.rrect(x + 6.0, iy, x + w - 6.0, iy + ITEM_H, 5.0, 0x2a2a2a, 255); }
            if i == cur { self.icon(&self.ic.check, x + 14.0, iy + (ITEM_H - 12.0) / 2.0, 12.0, T1); }
            texts.push(Text { s, font: F_BODY, r: (x + DROP_TEXT, iy, x + w - 14.0, iy + ITEM_H), color: T1, right: false, spacing: false });
            self.hit((x + 6.0, iy, w - 12.0, ITEM_H), Click::DropItem(i as u8));
        }
    }

    // ---------- the app menu (under the app icon)

    fn menu_rows(&self) -> Vec<(Option<usize>, f32)> {
        // a gap after "Settings"
        let mut y = MENU_Y + 6.0;
        let mut v = Vec::new();
        for i in 0..MENU.len() {
            v.push((Some(i), y));
            y += ITEM_H;
            if i == 1 { y += 6.0; }
        }
        v.push((None, y + 6.0));
        v
    }
    pub(crate) fn menu_item_at(&self, x: f32, y: f32) -> Option<usize> {
        if !(MENU_X + 6.0..MENU_X + MENU_W - 6.0).contains(&x) { return None; }
        self.menu_rows().into_iter().find_map(|(i, iy)| i.filter(|_| y >= iy && y < iy + ITEM_H))
    }
    pub(crate) unsafe fn draw_menu(&mut self, texts: &mut Vec<Text>) {
        let rows = self.menu_rows();
        let bottom = rows.last().map(|r| r.1).unwrap_or(MENU_Y + 200.0);
        self.hit((0.0, 0.0, self.w, self.h), Click::Block); // a click anywhere else closes the menu
        // a soft shadow (a few widening translucent layers) under the menu's surface
        for k in (1..=4).rev() {
            let e = k as f32 * 3.0;
            self.rrect(MENU_X - e * 0.5, MENU_Y - e * 0.3 + 6.0, MENU_X + MENU_W + e * 0.5, bottom + e + 4.0, 7.0 + e, 0x000000, 26);
        }
        self.rrect(MENU_X, MENU_Y, MENU_X + MENU_W, bottom, 7.0, 0x1d1d1d, 255);
        for (i, y) in rows {
            let Some(i) = i else { continue };
            if self.hot == Hot::Menu(i) { self.rrect(MENU_X + 6.0, y, MENU_X + MENU_W - 6.0, y + ITEM_H, 5.0, 0x2a2a2a, 255); }
            let (a, b) = MENU[i];
            texts.push(Text { s: w16(a), font: F_BODY, r: (MENU_X + 18.0, y, MENU_X + MENU_W - 70.0, y + ITEM_H), color: T1, right: false, spacing: false });
            if !b.is_empty() { texts.push(Text { s: w16(b), font: F_SMALL12, r: (MENU_X + MENU_W - 90.0, y, MENU_X + MENU_W - 18.0, y + ITEM_H), color: T3, right: true, spacing: false }); }
            self.hit((MENU_X + 6.0, y, MENU_W - 12.0, ITEM_H), Click::MenuItem(i));
        }
        self.hit(self.logo_hit(), Click::AppMenu);
    }
}

/// `a` of colour c over base (both 0xRRGGBB): how a dimmed (opacity) control looks.
pub(crate) fn mix(c: u32, base: u32, a: f32) -> u32 {
    let ch = |sh: u32| { let (x, y) = (((c >> sh) & 255) as f32, ((base >> sh) & 255) as f32); ((x * a + y * (1.0 - a)).round() as u32) << sh };
    ch(16) | ch(8) | ch(0)
}

impl Text {
    /// Move a box to sit centred between l and r (keeping its width).
    pub(crate) fn centre_in(mut self, l: f32, r: f32) -> Text {
        let w = self.r.2 - self.r.0;
        self.r.0 = l + ((r - l) - w) / 2.0; self.r.2 = self.r.0 + w;
        self
    }
    /// Centre a single line in its box, given its measured width.
    pub(crate) fn centered(mut self, w: f32) -> Text {
        let (l, t, r, b) = self.r;
        let x = l + ((r - l) - w) / 2.0;
        self.r = (x, t, x + w + 2.0, b);
        self
    }
}
