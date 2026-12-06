//! The search box. Editing: a caret and a selection (keys, Shift, Ctrl for whole words, the mouse: click, drag,
//! double-click), the clipboard, undo, long text scrolling inside the box, × to clear. Suggestions: as you type, what
//! the search finds (artists, albums, songs, lines of lyrics), best group first; recent searches when it's empty. And
//! marking where a search matched in the text the pages show.
use crate::*;
use library::List;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

const CF_UNICODETEXT: u32 = 13;
const MAX_LEN: usize = 512;
const RECENT_MAX: usize = 8;
/// The marking under matched text: a soft amber.
const MARK: u32 = 0xe8b84a;
const MARK_A: u8 = 46;

/// One line of the suggestions.
#[derive(Clone, PartialEq, Debug)]
pub(crate) enum Sug { Recent(String), Artist(u64), Album(u64), Track(u64), Lyric(u64, String), All, Save }

#[derive(Default)]
pub(crate) struct SearchState {
    /// The selection's other end (the caret is one end); None or equal to the caret: nothing selected.
    pub anchor: Option<usize>,
    /// The first character shown (long text scrolls so the caret stays in view).
    first: usize,
    undo: Vec<(Vec<u16>, usize)>, redo: Vec<(Vec<u16>, usize)>,
    typing: bool, // the last edit was typing (a run of typed characters is one undo step)
    pub items: Vec<Sug>,
    /// The line chosen with the arrow keys.
    pub pick: Option<usize>,
    /// Closed by Esc, Enter or the wheel until the next edit.
    pub shut: bool,
    pub recent: Vec<String>,
    /// Where the lines were drawn: (top, bottom, item) and the panel (l, t, r, b), for hovering.
    rows: Vec<(f32, f32, usize)>, panel: Option<(f32, f32, f32, f32)>,
    /// What the suggestions were made for (so "no results" isn't shown before the search ran).
    made_for: Option<Vec<u16>>,
    /// The look: 0 grouped, 1 compact, 2 top result (RT_SUGGEST=a|b|c while choosing).
    pub style: u8,
}

impl SearchState {
    pub fn new() -> SearchState {
        SearchState { style: match std::env::var("RT_SUGGEST").as_deref() { Ok("b") => 1, Ok("c") => 2, _ => 0 }, ..Default::default() }
    }
}

pub(crate) unsafe fn clip_get() -> Option<Vec<u16>> {
    OpenClipboard(None).ok()?;
    let r = (|| {
        let h = GetClipboardData(CF_UNICODETEXT).ok()?;
        let g = HGLOBAL(h.0);
        let p = GlobalLock(g) as *const u16;
        if p.is_null() { return None; }
        let mut n = 0;
        while *p.add(n) != 0 && n < 1 << 20 { n += 1; }
        let v = std::slice::from_raw_parts(p, n).to_vec();
        let _ = GlobalUnlock(g);
        Some(v)
    })();
    let _ = CloseClipboard();
    r
}
pub(crate) unsafe fn clip_set(s: &[u16]) {
    // no owner window: emptying the clipboard then sends nothing back to ours mid-update
    if OpenClipboard(None).is_err() { return; }
    let _ = EmptyClipboard();
    if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, (s.len() + 1) * 2) {
        let p = GlobalLock(g) as *mut u16;
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(s.as_ptr(), p, s.len());
            *p.add(s.len()) = 0;
            let _ = GlobalUnlock(g);
            if SetClipboardData(CF_UNICODETEXT, HANDLE(g.0)).is_err() { let _ = GlobalFree(g); }
        } else { let _ = GlobalFree(g); }
    }
    let _ = CloseClipboard();
}

fn is_space(c: u16) -> bool { c == 32 || c == 9 }

impl App {
    // ---------- editing

    /// The selected span (start, end), if any.
    pub(crate) fn q_sel(&self) -> Option<(usize, usize)> {
        let a = self.sb.anchor?.min(self.query.len());
        let c = self.caret.min(self.query.len());
        (a != c).then(|| (a.min(c), a.max(c)))
    }
    pub(crate) fn q_select_all(&mut self) { self.sb.anchor = Some(0); self.caret = self.query.len(); self.sb.typing = false; }
    /// Keeps a caret off the second half of a surrogate pair.
    fn q_fix(&self, i: usize) -> usize {
        let i = i.min(self.query.len());
        if i > 0 && i < self.query.len() && (0xdc00..0xe000).contains(&self.query[i]) { i - 1 } else { i }
    }
    /// Before an edit: the state goes on the undo list (a run of typing is one step).
    fn q_snapshot(&mut self, typing: bool) {
        if !(typing && self.sb.typing) {
            self.sb.undo.push((self.query.clone(), self.caret));
            if self.sb.undo.len() > 100 { self.sb.undo.remove(0); }
            self.sb.redo.clear();
        }
        self.sb.typing = typing;
    }
    /// The text changed: the search runs again after a pause, the suggestions open again.
    fn q_changed(&mut self) { self.sb.shut = false; self.sb.pick = None; self.caret_on = true; self.search_changed(); }
    /// Replaces the selection (or inserts at the caret).
    fn q_replace(&mut self, s: &[u16], typing: bool) {
        self.q_snapshot(typing);
        if let Some((a, b)) = self.q_sel() { self.query.drain(a..b); self.caret = a; }
        self.caret = self.caret.min(self.query.len());
        let s = &s[..s.len().min(MAX_LEN.saturating_sub(self.query.len()))];
        self.query.splice(self.caret..self.caret, s.iter().copied());
        self.caret += s.len();
        self.sb.anchor = None;
        self.q_changed();
    }
    fn q_remove(&mut self, a: usize, b: usize) {
        if a >= b { return; }
        self.q_snapshot(false);
        self.query.drain(a..b.min(self.query.len()));
        self.caret = a;
        self.sb.anchor = None;
        self.q_changed();
    }
    fn word_left(&self, i: usize) -> usize {
        let mut i = i;
        while i > 0 && is_space(self.query[i - 1]) { i -= 1; }
        while i > 0 && !is_space(self.query[i - 1]) { i -= 1; }
        i
    }
    fn word_right(&self, i: usize) -> usize {
        let (mut i, n) = (i, self.query.len());
        while i < n && !is_space(self.query[i]) { i += 1; }
        while i < n && is_space(self.query[i]) { i += 1; }
        i
    }
    fn q_restore(&mut self, redo: bool) {
        let (from, to) = if redo { (&mut self.sb.redo, &mut self.sb.undo) } else { (&mut self.sb.undo, &mut self.sb.redo) };
        let Some((q, c)) = from.pop() else { return };
        to.push((self.query.clone(), self.caret));
        self.query = q; self.caret = c.min(self.query.len());
        self.sb.anchor = None; self.sb.typing = false;
        self.q_changed();
    }
    /// A key while the box has the focus. True when it was the box's.
    pub(crate) fn q_key(&mut self, k: VIRTUAL_KEY, ctrl: bool) -> bool {
        let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
        let n = self.query.len();
        let to = |me: &mut Self, i: usize| {
            if shift { if me.sb.anchor.is_none() { me.sb.anchor = Some(me.caret); } } else { me.sb.anchor = None; }
            me.caret = me.q_fix(i); me.sb.typing = false;
        };
        match k {
            VK_LEFT => match (shift, self.q_sel()) {
                (false, Some((a, _))) => { self.sb.anchor = None; self.caret = a; }
                _ => { let i = if ctrl { self.word_left(self.caret) } else { self.caret.saturating_sub(1) }; to(self, i); }
            },
            VK_RIGHT => match (shift, self.q_sel()) {
                (false, Some((_, b))) => { self.sb.anchor = None; self.caret = b; }
                _ => { let i = if ctrl { self.word_right(self.caret) } else { (self.caret + 1).min(n) }; let i = if i < n && (0xdc00..0xe000).contains(&self.query[i]) { i + 1 } else { i }; to(self, i); }
            },
            VK_HOME => to(self, 0),
            VK_END => to(self, n),
            VK_BACK => match self.q_sel() {
                Some((a, b)) => self.q_remove(a, b),
                None => { let a = if ctrl { self.word_left(self.caret) } else { self.q_fix(self.caret.saturating_sub(1)) }; self.q_remove(a, self.caret); }
            },
            VK_DELETE => match self.q_sel() {
                Some((a, b)) => self.q_remove(a, b),
                None => { let b = if ctrl { self.word_right(self.caret) } else { (self.caret + 1).min(n) }; self.q_remove(self.caret, b); }
            },
            VK_A if ctrl => self.q_select_all(),
            VK_C if ctrl => { if let Some((a, b)) = self.q_sel() { unsafe { clip_set(&self.query[a..b]) } } }
            VK_X if ctrl => { if let Some((a, b)) = self.q_sel() { unsafe { clip_set(&self.query[a..b]) }; self.q_remove(a, b); } }
            VK_V if ctrl => {
                // one line: breaks and tabs become spaces
                if let Some(v) = unsafe { clip_get() } {
                    let v: Vec<u16> = v.into_iter().map(|c| if c == 13 || c == 10 || c == 9 { 32 } else { c }).filter(|&c| c >= 32).collect();
                    self.q_replace(&v, false);
                }
            }
            VK_Z if ctrl => self.q_restore(shift),
            VK_Y if ctrl => self.q_restore(true),
            VK_DOWN | VK_UP => {
                if !self.sug_visible() { return false; }
                let pickable: Vec<usize> = (0..self.sb.items.len()).collect();
                if pickable.is_empty() { return true; }
                let at = self.sb.pick.and_then(|p| pickable.iter().position(|&x| x == p));
                self.sb.pick = match (k == VK_DOWN, at) {
                    (true, None) => Some(pickable[0]),
                    (true, Some(i)) => Some(pickable[(i + 1).min(pickable.len() - 1)]),
                    (false, None) | (false, Some(0)) => None,
                    (false, Some(i)) => Some(pickable[i - 1]),
                };
            }
            VK_RETURN => {
                match self.sb.pick.filter(|_| self.sug_visible()) {
                    Some(i) => { self.sug_go(i); }
                    None => {
                        // the search now (not after the typing pause), and the suggestions close over its results
                        unsafe { let _ = KillTimer(self.hwnd, 4); }
                        self.apply_query(); self.open = None; self.jump(Region::Main, 0); self.list_reveal = true;
                        self.commit_recent();
                        self.sb.shut = true;
                    }
                }
            }
            _ => return false,
        }
        self.caret_on = true;
        true
    }
    /// A typed character while the box has the focus.
    pub(crate) fn q_char(&mut self, ch: u16) -> bool {
        if ch < 32 || ch == 127 { return false; }
        self.q_replace(&[ch], true);
        true
    }
    /// Clears the box (× or Esc).
    pub(crate) fn q_clear(&mut self) {
        if self.query.is_empty() { return; }
        self.q_snapshot(false);
        self.query.clear(); self.caret = 0; self.sb.anchor = None; self.sb.first = 0;
        unsafe { let _ = KillTimer(self.hwnd, 4); }
        self.apply_query(); self.open = None; self.jump(Region::Main, 0);
        self.sb.shut = false; self.sb.pick = None;
    }

    // ---------- the mouse in the box

    /// The text's span in the box (the hint, or × when there's text, at the right end).
    pub(crate) fn q_area(&self) -> (f32, f32) {
        let (sl, sr, _) = self.search_box();
        (sl + 32.0, sr - if self.query.is_empty() { 60.0 } else { 32.0 })
    }
    unsafe fn q_caret_at(&self, x: f32) -> usize {
        let (tx, _) = self.q_area();
        let f = self.sb.first.min(self.query.len());
        let rel = x - tx;
        if rel <= 0.0 { return f; }
        let mut prev = 0.0;
        for i in f + 1..=self.query.len() {
            let w = self.text_w(&self.query[f..i], F_BODY);
            if w >= rel { return self.q_fix(if rel - prev < w - rel { i - 1 } else { i }); }
            prev = w;
        }
        self.query.len()
    }
    /// A press in the box: the caret goes there (Shift: the selection grows to it); a drag then selects.
    pub(crate) unsafe fn q_press(&mut self, x: f32) {
        let i = self.q_caret_at(x);
        let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
        if shift { if self.sb.anchor.is_none() { self.sb.anchor = Some(self.caret); } } else { self.sb.anchor = Some(i); }
        self.caret = i; self.sb.typing = false; self.caret_on = true;
    }
    pub(crate) unsafe fn q_drag(&mut self, x: f32) { self.caret = self.q_caret_at(x); self.caret_on = true; }
    /// A double-click in the box: the word there.
    pub(crate) unsafe fn q_word_at(&mut self, x: f32) {
        let i = self.q_caret_at(x);
        let (mut a, mut b) = (i, i);
        while a > 0 && !is_space(self.query[a - 1]) { a -= 1; }
        while b < self.query.len() && !is_space(self.query[b]) { b += 1; }
        if a == b { self.q_select_all(); return; }
        self.sb.anchor = Some(a); self.caret = b;
    }

    // ---------- drawing the box

    /// The search field: placeholder or the text (scrolled to keep the caret in view), the selection, the caret, ×.
    pub(crate) unsafe fn draw_search(&mut self, texts: Option<&mut Vec<Text>>) {
        let (sl, sr, _) = self.search_box();
        self.rrect(sl, TY - 13.0, sr, TY + 13.0, 5.0, if self.focus { 0x222222 } else { 0x1c1c1c }, 255);
        if self.focus && self.sug_visible() { self.rrect(sl, TY + 5.0, sr, TY + 13.0, 0.0, 0x222222, 255); } // joined to the panel below
        self.icon(&self.ic.search, sl + 9.0, TY - 8.0, 16.0, if self.focus { T2 } else { T3 });
        let (tx, rx) = self.q_area();
        let mut t: Vec<Text> = Vec::new();
        if self.query.is_empty() {
            t.push(Text { s: w16("Ctrl+F"), font: F_SMALL, r: (sr - 70.0, TY - 13.0, sr - 10.0, TY + 13.0), color: T3, right: true, spacing: false });
            t.push(Text { s: w16("Search library"), font: F_BODY, r: (tx, TY - 13.0, rx, TY + 13.0), color: T3, right: false, spacing: false });
        } else {
            // scroll: the caret in view, and no empty room at the end while there's hidden text before
            let avail = rx - tx - 2.0;
            let n = self.query.len();
            let caret = self.caret.min(n);
            let mut f = self.sb.first.min(caret);
            while f < caret && self.text_w(&self.query[f..caret], F_BODY) > avail { f += 1; }
            while f > 0 && self.text_w(&self.query[f - 1..n], F_BODY) <= avail { f -= 1; }
            f = self.q_fix(f);
            self.sb.first = f;
            let px = |me: &Self, i: usize| tx + me.text_w(&me.query[f..i.max(f)], F_BODY);
            if let (true, Some((a, b))) = (self.focus, self.q_sel()) {
                let (xa, xb) = (px(self, a), px(self, b).min(rx));
                if xb > xa { self.rect(xa, TY - 9.0, xb, TY + 9.0, 0x3d4a5c); }
            }
            t.push(Text { s: self.query[f..].to_vec(), font: F_BODY, r: (tx, TY - 13.0, rx, TY + 13.0), color: T1, right: false, spacing: false });
            self.icon(&self.ic.close16, sr - 23.0, TY - 7.0, 14.0, T3);
            if self.focus && self.caret_on && self.q_sel().is_none() {
                let cx = px(self, caret).min(rx);
                self.rect(cx, TY - 8.0, cx + 1.0, TY + 8.0, T1);
            }
        }
        match texts { Some(v) => v.extend(t), None => self.draw_texts(&t) }
    }
    /// Only the search box (the caret blinking): returns the pixels to repaint.
    pub(crate) unsafe fn render_search(&mut self) -> RECT {
        let (sl, sr, _) = self.search_box();
        self.rect(sl - 2.0, TY - 15.0, sr + 2.0, TY + 13.0, BAR_TONE);
        if !(self.focus && self.sug_visible()) { self.rect(sl - 2.0, TY + 13.0, sr + 2.0, TY + 15.0, BAR_TONE); }
        self.draw_search(None);
        let s = self.s;
        RECT { left: ((sl - 2.0) * s) as i32, top: ((TY - 15.0) * s) as i32, right: ((sr + 2.0) * s).ceil() as i32, bottom: ((TY + 15.0) * s).ceil() as i32 }
    }

    // ---------- recent searches

    /// The search as typed goes to the top of the recent ones.
    pub(crate) fn commit_recent(&mut self) {
        let q = String::from_utf16_lossy(&self.query).trim().to_string();
        if q.is_empty() || self.sq.is_empty() { return; }
        self.sb.recent.retain(|r| r != &q);
        self.sb.recent.insert(0, q);
        self.sb.recent.truncate(RECENT_MAX);
        self.lib.save_state(&[("recent", self.sb.recent.join("\n"))]);
    }
    pub(crate) fn load_recent(&mut self) {
        self.sb.recent = self.lib.load_state().get("recent").map(|v| v.split('\n').filter(|x| !x.is_empty()).map(String::from).take(RECENT_MAX).collect()).unwrap_or_default();
    }

    // ---------- suggestions

    /// The suggestions show while the box has the focus (not after Esc, Enter or a wheel turn, until the next edit).
    /// While typing, the last search's stay up until the new one has run (no blinking between keys) — but recent
    /// searches don't stand in for results.
    pub(crate) fn sug_visible(&self) -> bool {
        self.focus && !self.sb.shut && (self.query.is_empty() || self.sb.made_for.as_ref().is_some_and(|m| !m.is_empty()))
    }
    /// Remakes the suggestions from the search's results (best group first).
    pub(crate) fn sug_refresh(&mut self) {
        self.sb.pick = None;
        self.sb.items.clear();
        self.sb.made_for = Some(self.query.clone());
        if self.query.is_empty() {
            self.sb.items = self.sb.recent.iter().cloned().map(Sug::Recent).collect();
            return;
        }
        if self.sq.is_empty() { return; }
        let p = self.sq.phrase.clone();
        // how well a name matches: whole, from its start, inside, or only elsewhere
        let rank = |name: &str| -> u8 {
            if p.is_empty() { return 3; }
            let k = library::norm(name);
            if k == p { 0 } else if k.starts_with(&p) { 1 } else if k.contains(&p) { 2 } else { 3 }
        };
        let artists: Vec<Sug> = self.lib.ids(List::Artists, 0, 3).into_iter().map(Sug::Artist).collect();
        let albums: Vec<Sug> = self.lib.ids(List::Albums, 0, 4).into_iter().map(Sug::Album).collect();
        let tracks: Vec<Sug> = self.lib.ids(List::Tracks, 0, 5).into_iter().map(Sug::Track).collect();
        let lyrics: Vec<Sug> = self.lib.lyric_hits(&self.sq.lyric_phrase(), 2).into_iter().map(|(t, l)| Sug::Lyric(t, l)).collect();
        let lyrics_asked = self.sq.lyric_phrase() != self.sq.phrase;
        let score = |g: &Vec<Sug>| -> u8 {
            match g.first() {
                Some(Sug::Artist(a)) => rank(&self.lib.artist(*a).name),
                Some(Sug::Album(a)) => rank(&self.lib.album(*a).title),
                Some(Sug::Track(t)) => rank(&self.lib.track(*t).title),
                Some(Sug::Lyric(..)) => if lyrics_asked { 0 } else { 3 }, // a lyrics: search shows its lines first
                _ => 9,
            }
        };
        let mut groups = vec![artists, albums, tracks, lyrics];
        groups.sort_by_key(|g| score(g)); // stable: ties keep artists, albums, songs, lyrics
        for g in groups { self.sb.items.extend(g); }
        if !self.sb.items.is_empty() { self.sb.items.push(Sug::All); self.sb.items.push(Sug::Save); }
    }
    /// What choosing a suggestion does.
    pub(crate) fn sug_go(&mut self, i: usize) -> bool {
        let Some(item) = self.sb.items.get(i).cloned() else { return false };
        if let Sug::Recent(q) = &item {
            self.query = w16(q); self.caret = self.query.len(); self.sb.anchor = None; self.sb.first = 0; self.sb.typing = false;
            unsafe { let _ = KillTimer(self.hwnd, 4); }
            self.apply_query(); self.open = None; self.jump(Region::Main, 0); self.list_reveal = true;
            self.commit_recent();
            return true;
        }
        if item == Sug::Save { let q = String::from_utf16_lossy(&self.query); self.commit_recent(); self.pl_save_search(&q); self.focus = false; self.sb.shut = true; return true; }
        if item != Sug::All { self.commit_recent(); }
        unsafe { let _ = KillTimer(self.hwnd, 4); }
        if self.sb.made_for.as_deref() != Some(&self.query[..]) { self.apply_query(); }
        match item {
            Sug::Artist(a) => { self.select_tab(1); self.art_sel = Some(a); self.art_alb = None; self.list_reveal = true; }
            Sug::Album(al) => { self.select_tab(0); self.open = Some(al); self.reveal = true; }
            Sug::Track(t) => {
                let ids = self.lib.album_tracks(self.lib.track(t).album);
                let i = ids.iter().position(|&x| x == t).unwrap_or(0);
                self.play_list(ids, i);
            }
            Sug::Lyric(t, line) => {
                // the song from the line, with its words showing
                let at = self.lib.lyrics(t).into_iter().find(|(_, l)| *l == line).map(|(s, _)| s).unwrap_or(0.0);
                let ids = self.lib.album_tracks(self.lib.track(t).album);
                let i = ids.iter().position(|&x| x == t).unwrap_or(0);
                self.qi = i as u64; self.queue = Queue::List(ids); self.jump(Region::Side, 0);
                self.playing = true; self.start((at - 0.3).max(0.0));
                self.pane = Some(Pane::Lyrics);
            }
            _ => { self.commit_recent(); self.open = None; self.jump(Region::Main, 0); self.list_reveal = true; }
        }
        self.focus = false; self.sb.shut = true;
        true
    }
    /// Forgets one recent search (its × in the list).
    pub(crate) fn recent_del(&mut self, i: usize) -> bool {
        let Some(Sug::Recent(q)) = self.sb.items.get(i).cloned() else { return false };
        self.sb.recent.retain(|r| r != &q);
        self.lib.save_state(&[("recent", self.sb.recent.join("\n"))]);
        self.sug_refresh();
        true
    }
    /// The suggestion under the pointer.
    pub(crate) fn sug_at(&self, x: f32, y: f32) -> Option<usize> {
        let (l, t, r, b) = self.sb.panel?;
        if x < l || x >= r || y < t || y >= b { return None; }
        self.sb.rows.iter().find(|(a, z, _)| y >= *a && y < *z).map(|r| r.2)
    }
    pub(crate) fn in_sug_panel(&self, x: f32, y: f32) -> bool { self.sb.panel.is_some_and(|(l, t, r, b)| x >= l && x < r && y >= t && y < b) }

    /// A small square cover (rounded), or the disc mark when the album has none.
    pub(crate) unsafe fn small_cover(&mut self, album: u64, x: f32, y: f32, size: f32) {
        let s = self.s;
        let px = (size * s).round() as u32;
        let (l, t) = ((x * s).round(), (y * s).round());
        if self.ensure_thumb(album, px) {
            let img = &self.thumbs[&(album, px)].img;
            if let Some(path) = rounded(l, t, px as f32, (4.0 * s).round()) {
                let mut pnt = ts::Paint::default();
                pnt.shader = ts::Pattern::new(img.as_ref(), ts::SpreadMode::Pad, ts::FilterQuality::Nearest, 1.0, ts::Transform::from_translate(l, t));
                pnt.anti_alias = true;
                self.pm().fill_path(&path, &pnt, ts::FillRule::Winding, ts::Transform::identity(), None);
            }
            return;
        }
        self.rrect(x, y, x + size, y + size, 4.0, 0x262626, 255);
        self.icon(&self.ic.disc, x + size * 0.22, y + size * 0.22, size * 0.56, 0x4a4a4a);
    }

    /// Marks where the search matched in a left-aligned line drawn in `r` (behind its text), on a page showing a
    /// search's results.
    pub(crate) unsafe fn mark_text(&mut self, s: &[u16], font: usize, r: (f32, f32, f32, f32), top: f32, bottom: f32) {
        if self.sq.is_empty() { return; }
        let words = self.sq.marks();
        self.marks_in(s, font, r, &words, Some((top, bottom)));
    }
    /// Draws the marks for `words` in a line: rounded amber behind each match, none past where the line is cut with
    /// "…" (DirectWrite drops the whole character that doesn't fit, then adds the ellipsis). `clip`: rows to stay in.
    unsafe fn marks_in(&mut self, s: &[u16], font: usize, r: (f32, f32, f32, f32), words: &[String], clip: Option<(f32, f32)>) {
        if words.is_empty() { return; }
        let spans = library::marks(&String::from_utf16_lossy(s), words);
        if spans.is_empty() { return; }
        let (l, t, rr, b) = r;
        let width = rr - l;
        // the characters shown: all of them, or those that fit with the ellipsis after them
        let shown = if self.text_w(s, font) <= width { s.len() } else {
            let room = width - self.text_w(&w16("\u{2026}"), font);
            let (mut lo, mut hi) = (0usize, s.len());
            while lo < hi { let m = (lo + hi + 1) / 2; if self.text_w(&s[..m], font) <= room { lo = m } else { hi = m - 1 } }
            lo
        };
        let cy = (t + b) / 2.0;
        let fh = if font == F_PANEL_TITLE { 13.0 } else if font == F_SMALL { 9.0 } else { 9.5 };
        for (a, z) in spans {
            let (a, z) = (a.min(shown), z.min(shown));
            if z <= a { continue; }
            let (xa, xb) = (l + self.text_w(&s[..a], font), l + self.text_w(&s[..z], font));
            if xb - xa < 2.0 { continue; }
            match clip {
                Some((ct, cb)) => self.rrect_in(xa - 1.5, cy - fh, xb + 1.5, cy + fh, 3.0, MARK, MARK_A, ct, cb),
                None => self.rrect(xa - 1.5, cy - fh, xb + 1.5, cy + fh, 3.0, MARK, MARK_A),
            }
        }
    }

    /// The suggestions, under the box, over everything.
    pub(crate) unsafe fn draw_suggest(&mut self, texts: &mut Vec<Text>) {
        self.sb.rows.clear();
        self.sb.panel = None;
        if !self.sug_visible() { return; }
        let (sl, sr, _) = self.search_box();
        let style = self.sb.style;
        let w = (sr - sl).max(420.0).min(self.w - 24.0);
        let (x0, x1) = (sr - w, sr);
        let y0 = TY + 13.0;
        let maxb = self.h - BAR - 10.0;
        let empty_q = self.query.is_empty();
        let marks = self.sq.marks();
        // the lines, laid out first: (height, kind) — kind: Some(item) a choosable line, None a heading or a note
        enum Line { Head(&'static str), Item(usize, f32), Top(usize), Note(String, String), Hint }
        let mut lines: Vec<Line> = Vec::new();
        let items = self.sb.items.clone();
        let row_h = if style == 1 { 38.0 } else { 48.0 };
        if empty_q {
            if !items.is_empty() { lines.push(Line::Head("Recent searches")); }
            for (i, _) in items.iter().enumerate() { lines.push(Line::Item(i, 34.0)); }
            lines.push(Line::Hint);
        } else if items.is_empty() {
            let filt = String::from_utf16_lossy(&self.query).contains(':') || String::from_utf16_lossy(&self.query).contains('>') || String::from_utf16_lossy(&self.query).contains('<');
            lines.push(Line::Note(format!("No results for \u{201c}{}\u{201d}", String::from_utf16_lossy(&self.query).trim()), if filt { "Check the spelling, or try removing a filter".into() } else { "Check the spelling, or try fewer words".into() }));
        } else {
            let mut kind = "";
            for (i, it) in items.iter().enumerate() {
                if style == 2 && i == 0 && *it != Sug::All { lines.push(Line::Head("Top result")); lines.push(Line::Top(i)); continue; }
                let k = match it { Sug::Artist(_) => "Artists", Sug::Album(_) => "Albums", Sug::Track(_) => "Songs", Sug::Lyric(..) => "In lyrics", _ => "" };
                if style != 1 && !k.is_empty() && k != kind { lines.push(Line::Head(k)); }
                kind = k;
                lines.push(Line::Item(i, if matches!(it, Sug::All | Sug::Save) { 38.0 } else { row_h }));
            }
        }
        let lh = |l: &Line| match l { Line::Head(_) => 28.0, Line::Item(_, h) => *h, Line::Top(_) => 92.0, Line::Note(..) => 64.0, Line::Hint => 40.0 };
        let mut total = 8.0;
        let mut shown = 0;
        for l in &lines { if y0 + total + lh(l) + 8.0 > maxb { break; } total += lh(l); shown += 1; }
        while shown > 0 && matches!(lines[shown - 1], Line::Head(_)) { shown -= 1; total -= 28.0; }
        let y1 = y0 + total + 8.0;
        // the panel: a soft shadow, the surface, joined to the box above
        for k in (1..=4).rev() {
            let e = k as f32 * 3.0;
            self.rrect(x0 - e * 0.5, y0 - e * 0.3 + 6.0, x1 + e * 0.5, y1 + e + 4.0, 8.0 + e, 0x000000, 26);
        }
        self.rrect(x0, y0 - 6.0, x1, y1, 8.0, 0x222222, 255);
        if x0 < sl - 1.0 { self.rect(sl + 5.0, y0 - 6.0, sr, y0, 0x222222); }
        self.rect(x0 + 12.0, y0, x1 - 12.0, y0 + 1.0, 0x2e2e2e);
        self.sb.panel = Some((x0, y0 - 6.0, x1, y1));
        self.hit((x0, y0 - 6.0, x1 - x0, y1 - y0 + 6.0), Click::SugPanel);
        // what the lines show, decoded together
        let px = (if style == 1 { 26.0 } else { 34.0 } * self.s).round() as u32;
        let tpx = (64.0 * self.s).round() as u32;
        let mut keys: Vec<(u64, u32)> = Vec::new();
        for l in lines.iter().take(shown) {
            let (i, p) = match l { Line::Item(i, _) => (*i, px), Line::Top(i) => (*i, tpx), _ => continue };
            match &items[i] {
                Sug::Album(a) => keys.push((*a, p)),
                Sug::Track(t) | Sug::Lyric(t, _) => keys.push((self.lib.track(*t).album, p)),
                Sug::Artist(a) => { let ar = self.lib.artist(*a); if let Some(k) = if ar.pic { Some(pages::PIC | *a) } else { self.lib.artist_first_cover(*a) } { keys.push((k, p)); } }
                _ => {}
            }
        }
        let wants = self.want_thumbs(&keys);
        self.fetch(wants);
        let (lx, rx) = (x0 + 10.0, x1 - 10.0);
        let mut y = y0 + 4.0;
        for l in lines.iter().take(shown) {
            let h = lh(l);
            match l {
                Line::Head(name) => {
                    texts.push(Text { s: w16(&name.to_uppercase()), font: F_CAPS, r: (lx + 8.0, y + 6.0, rx, y + h), color: T3, right: false, spacing: true });
                }
                Line::Hint => {
                    self.rect(lx + 8.0, y + 4.0, rx - 8.0, y + 5.0, 0x2e2e2e);
                    texts.push(Text { s: w16("Filters:  artist:  album:  year:2010  format:flac  rating>=4  is:loved  lyrics:"), font: F_SMALL12, r: (lx + 8.0, y + 6.0, rx - 8.0, y + h), color: T3, right: false, spacing: false });
                }
                Line::Note(a, b) => {
                    texts.push(Text { s: w16(a), font: F_BODY, r: (lx + 8.0, y + 10.0, rx - 8.0, y + 32.0), color: T1, right: false, spacing: false });
                    texts.push(Text { s: w16(b), font: F_SMALL, r: (lx + 8.0, y + 32.0, rx - 8.0, y + 52.0), color: T3, right: false, spacing: false });
                }
                Line::Top(i) | Line::Item(i, _) => {
                    let i = *i;
                    let top = matches!(l, Line::Top(_));
                    let on = self.sb.pick == Some(i) || self.hot == Hot::Sug(i);
                    if on { self.rrect(lx, y + 1.0, rx, y + h - 1.0, 6.0, 0x2e2e2e, 255); }
                    self.sb.rows.push((y, y + h, i));
                    self.hit((lx, y, rx - lx, h), Click::Sug(i as u8));
                    let art = if top { 64.0 } else if style == 1 { 26.0 } else { 34.0 };
                    let ax = lx + 8.0;
                    let ay = y + (h - art) / 2.0;
                    let tx = ax + art + 12.0;
                    let (title, sub, right): (String, String, String) = match &items[i] {
                        Sug::Recent(q) => {
                            self.icon(&self.ic.search, ax + 2.0, y + (h - 14.0) / 2.0, 14.0, T3);
                            if on {
                                self.icon(&self.ic.close16, rx - 26.0, y + (h - 12.0) / 2.0, 12.0, T3);
                                self.hit((rx - 32.0, y, 28.0, h), Click::RecentDel(i as u8));
                            }
                            texts.push(Text { s: w16(q), font: F_BODY, r: (ax + 26.0, y, rx - 36.0, y + h), color: T1, right: false, spacing: false });
                            y += h; continue;
                        }
                        Sug::All => {
                            texts.push(Text { s: w16(&format!("See all results for \u{201c}{}\u{201d}", String::from_utf16_lossy(&self.query).trim())), font: F_BODY, r: (ax + 26.0, y, rx - 60.0, y + h), color: T2, right: false, spacing: false });
                            self.icon(&self.ic.search, ax + 2.0, y + (h - 14.0) / 2.0, 14.0, T3);
                            texts.push(Text { s: w16("Enter"), font: F_SMALL12, r: (rx - 60.0, y, rx - 10.0, y + h), color: T3, right: true, spacing: false });
                            y += h; continue;
                        }
                        Sug::Save => {
                            texts.push(Text { s: w16("Save as smart playlist"), font: F_BODY, r: (ax + 26.0, y, rx - 60.0, y + h), color: T2, right: false, spacing: false });
                            self.rrect(ax + 3.0, y + h / 2.0 - 0.75, ax + 15.0, y + h / 2.0 + 0.75, 0.5, T3, 255);
                            self.rrect(ax + 8.25, y + h / 2.0 - 6.0, ax + 9.75, y + h / 2.0 + 6.0, 0.5, T3, 255);
                            y += h; continue;
                        }
                        Sug::Artist(a) => {
                            let ar = self.lib.artist(*a);
                            self.artist_avatar(*a, ar.pic, ax, ay, art, 1.0);
                            (ar.name.clone(), format!("Artist \u{00b7} {} album{}", thousands(ar.n_albums), if ar.n_albums == 1 { "" } else { "s" }), String::new())
                        }
                        Sug::Album(a) => {
                            let al = self.lib.album(*a);
                            self.small_cover(*a, ax, ay, art);
                            let mut sub = vec!["Album".to_string(), al.artist.clone()];
                            if !al.year.is_empty() { sub.push(al.year.clone()); }
                            (al.title.clone(), sub.join(" \u{00b7} "), String::new())
                        }
                        Sug::Track(t) => {
                            let tr = self.lib.track(*t);
                            self.small_cover(tr.album, ax, ay, art);
                            let al = self.lib.album(tr.album).title.clone();
                            (tr.title.clone(), format!("Song \u{00b7} {} \u{00b7} {}", tr.artist, al), fmt_time(tr.secs))
                        }
                        Sug::Lyric(t, line) => {
                            let tr = self.lib.track(*t);
                            self.small_cover(tr.album, ax, ay, art);
                            (format!("\u{201c}{}\u{201d}", line.trim()), format!("{} \u{00b7} {}", tr.title, tr.artist), String::new())
                        }
                    };
                    let kind = match &items[i] { Sug::Artist(_) => "Artist", Sug::Album(_) => "Album", Sug::Track(_) => "Song", Sug::Lyric(..) => "Lyrics", _ => "" };
                    let rw = if !right.is_empty() { self.text_w(&w16(&right), F_SMALL) + 8.0 } else if style == 1 { self.text_w(&w16(kind), F_SMALL12) + 8.0 } else { 0.0 };
                    let tr_ = rx - 10.0 - rw;
                    let (tf, tf_h) = if top { (F_PANEL_TITLE, 26.0) } else { (F_BODY, 20.0) };
                    if style == 1 && !top {
                        // compact: the name, then what it is, on one line
                        let tw = self.text_w(&w16(&title), F_BODY).min(tr_ - tx);
                        let r = (tx, y, tx + tw + 2.0, y + h);
                        self.marks_in(&w16(&title), F_BODY, r, &marks, None);
                        texts.push(Text { s: w16(&title), font: F_BODY, r, color: T1, right: false, spacing: false });
                        let sub2 = sub.split(" \u{00b7} ").skip(1).collect::<Vec<_>>().join(" \u{00b7} ");
                        if tx + tw + 12.0 < tr_ { texts.push(Text { s: w16(&sub2), font: F_SMALL, r: (tx + tw + 10.0, y, tr_, y + h), color: T3, right: false, spacing: false }); }
                        if right.is_empty() { texts.push(Text { s: w16(kind), font: F_SMALL12, r: (rx - 10.0 - rw, y, rx - 10.0, y + h), color: T3, right: true, spacing: false }); }
                    } else {
                        let mid = y + h / 2.0;
                        let r = (tx, mid - tf_h + 2.0, tr_, mid + 1.0);
                        self.marks_in(&w16(&title), tf, r, &marks, None);
                        texts.push(Text { s: w16(&title), font: tf, r, color: T1, right: false, spacing: false });
                        let sub = if top { sub } else { sub.split(" \u{00b7} ").skip(if matches!(items[i], Sug::Lyric(..)) { 0 } else { 1 }).collect::<Vec<_>>().join(" \u{00b7} ") };
                        texts.push(Text { s: w16(&sub), font: F_SMALL, r: (tx, mid + 1.0, tr_, mid + 19.0), color: T3, right: false, spacing: false });
                    }
                    if !right.is_empty() { texts.push(Text { s: w16(&right), font: F_SMALL, r: (rx - 10.0 - rw, y, rx - 10.0, y + h), color: T3, right: true, spacing: false }); }
                }
            }
            y += h;
        }
    }
}

/// A rounded square path (l, t, side, radius) in pixels.
fn rounded(l: f32, t: f32, side: f32, r: f32) -> Option<ts::Path> {
    let mut pb = ts::PathBuilder::new();
    let (x1, y1) = (l + side, t + side);
    pb.move_to(l + r, t);
    pb.line_to(x1 - r, t); pb.quad_to(x1, t, x1, t + r);
    pb.line_to(x1, y1 - r); pb.quad_to(x1, y1, x1 - r, y1);
    pb.line_to(l + r, y1); pb.quad_to(l, y1, l, y1 - r);
    pb.line_to(l, t + r); pb.quad_to(l, t, l + r, t);
    pb.close();
    pb.finish()
}
