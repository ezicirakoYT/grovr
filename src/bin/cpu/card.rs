//! What the cards that look things up online share (covers, lyrics, tags): the card itself over the dimmed page, its
//! buttons, and a one-line text box that takes the keys.
use crate::*;

/// A one-line text box: its text, the caret, and whether all of it is chosen (typing replaces it).
#[derive(Default)]
pub(crate) struct Line { pub text: Vec<u16>, pub caret: usize, pub all: bool }
impl Line {
    pub fn new(s: &str) -> Line { let text = w16(s); Line { caret: text.len(), all: !text.is_empty(), text } }
    pub fn string(&self) -> String { String::from_utf16_lossy(&self.text).trim().to_string() }
    /// A key: true when it was the box's.
    pub fn key(&mut self, k: VIRTUAL_KEY, ctrl: bool) -> bool {
        let n = self.text.len();
        match k {
            VK_BACK => { if self.all { self.text.clear(); self.caret = 0; } else if self.caret > 0 { self.caret -= 1; self.text.remove(self.caret); } self.all = false; }
            VK_DELETE => { if self.all { self.text.clear(); self.caret = 0; } else if self.caret < n { self.text.remove(self.caret); } self.all = false; }
            VK_LEFT => { self.caret = if self.all { 0 } else { self.caret.saturating_sub(1) }; self.all = false; }
            VK_RIGHT => { self.caret = if self.all { n } else { (self.caret + 1).min(n) }; self.all = false; }
            VK_HOME => { self.caret = 0; self.all = false; }
            VK_END => { self.caret = n; self.all = false; }
            VK_A if ctrl => self.all = n > 0,
            VK_C if ctrl => { if self.all { unsafe { searchbox::clip_set(&self.text) } } }
            VK_X if ctrl => { if self.all { unsafe { searchbox::clip_set(&self.text) }; self.text.clear(); self.caret = 0; self.all = false; } }
            VK_V if ctrl => {
                if let Some(v) = unsafe { searchbox::clip_get() } {
                    let v: Vec<u16> = v.into_iter().map(|c| if c == 13 || c == 10 || c == 9 { 32 } else { c }).filter(|&c| c >= 32).collect();
                    if self.all { self.text.clear(); self.caret = 0; self.all = false; }
                    self.text.splice(self.caret..self.caret, v.iter().copied());
                    self.caret += v.len();
                }
            }
            _ => return false,
        }
        true
    }
    pub fn char(&mut self, ch: u16) {
        if ch < 32 || ch == 127 { return; }
        if self.all { self.text.clear(); self.caret = 0; self.all = false; }
        self.text.insert(self.caret, ch);
        self.caret += 1;
    }
}

impl App {
    /// A card's box: at most w × h DIPs, centred over the page above the play bar (which stays live: it redraws on its
    /// own while music plays), 40 DIPs clear of the sides and 28 of the bar and the top (its shadow fits).
    pub(crate) fn card_box(&self, w: f32, h: f32) -> (f32, f32, f32, f32) {
        let avail = self.h - BAR;
        let (cw, ch) = ((self.w - 80.0).min(w), (avail - 56.0).min(h).max(120.0));
        let (l, t) = (((self.w - cw) / 2.0).round(), ((avail - ch) / 2.0).round().max(TOP));
        (l, t, l + cw, t + ch)
    }
    /// Everything above the play bar dimmed (nothing there but the card answers the pointer; the bar stays live and
    /// lit), the card with its shadow, its title and the line under it, and its × (answering `close` when given).
    pub(crate) unsafe fn card_frame(&mut self, (l, t, r, b): (f32, f32, f32, f32), title: &str, sub: &str, close: Option<Click>) {
        self.rrect(0.0, 0.0, self.w, self.h - BAR, 0.0, 0x000000, 150);
        self.hit((0.0, 0.0, self.w, self.h - BAR), Click::Block);
        for k in (1..=5).rev() { let e = k as f32 * 4.0; self.rrect(l - e * 0.5, t - e * 0.3 + 8.0, r + e * 0.5, b + e + 6.0, 12.0 + e, 0x000000, 30); }
        self.rrect(l, t, r, b, 12.0, 0x1c1c1c, 255);
        self.text(Text { s: w16(title), font: F_PANEL_TITLE, r: (l + 28.0, t + 20.0, r - 60.0, t + 46.0), color: T1, right: false, spacing: false });
        self.text(Text { s: w16(sub), font: F_SMALL12, r: (l + 28.0, t + 46.0, r - 60.0, t + 64.0), color: T3, right: false, spacing: false });
        self.icon(&self.ic.close16, r - 40.0, t + 22.0, 16.0, T2);
        if let Some(c) = close { self.hit((r - 48.0, t + 14.0, 32.0, 32.0), c); }
    }
    /// A button's width for its label.
    pub(crate) unsafe fn button_w(&self, label: &str, primary: bool) -> f32 {
        if primary { self.text_w(&w16(label), F_SEMI) + 40.0 } else { self.text_w(&w16(label), F_BODY) + 36.0 }
    }
    /// A button at (x, y), 32 DIPs tall: the primary one light, the others dark; answering `click` when it's on.
    pub(crate) unsafe fn card_button(&mut self, x: f32, y: f32, label: &str, primary: bool, on: bool, click: Click) {
        let w = self.button_w(label, primary);
        let (bg, fg) = match (primary, on) { (true, true) => (0xdedede, 0x141414), (true, false) => (0x3a3a3a, 0x8a8a8a), (false, true) => (0x262626, T1), (false, false) => (0x262626, T3) };
        self.rrect(x, y, x + w, y + 32.0, 6.0, bg, 255);
        let font = if primary { F_SEMI } else { F_BODY };
        self.text(Text { s: w16(label), font, r: (x, y, x + w, y + 32.0), color: fg, right: false, spacing: false }.centered(self.text_w(&w16(label), font)));
        if on { self.hit((x, y, w, 32.0), click); }
    }
    /// The text box at (l, y) to r, 32 DIPs tall, with a magnifier; it always has the keys while its card is open.
    pub(crate) unsafe fn line_box(&mut self, line: &Line, l: f32, y: f32, r: f32) {
        self.rrect(l, y, r, y + 32.0, 5.0, 0x2a2a2a, 255);
        self.rrect(l, y + 31.0, r, y + 32.0, 0.0, 0x6a6a6a, 255);
        self.icon(&self.ic.search, l + 10.0, y + 9.0, 14.0, T3);
        let tx = l + 32.0;
        if line.all && !line.text.is_empty() { let w = self.text_w(&line.text, F_BODY); self.rect(tx - 1.0, y + 8.0, (tx + w + 1.0).min(r - 6.0), y + 24.0, 0x3d4a5c); }
        self.text(Text { s: line.text.clone(), font: F_BODY, r: (tx, y, r - 8.0, y + 32.0), color: T1, right: false, spacing: false });
        if !line.all { let cx = (tx + self.text_w(&line.text[..line.caret.min(line.text.len())], F_BODY)).min(r - 7.0); self.rect(cx, y + 8.0, cx + 1.0, y + 24.0, T1); }
    }
    /// A small toggle: a box with a tick when on, and its label; answering `click`.
    pub(crate) unsafe fn card_tick(&mut self, x: f32, y: f32, label: &str, on: bool, click: Option<Click>) -> f32 {
        self.rrect(x, y + 3.0, x + 16.0, y + 19.0, 4.0, if on { 0xdedede } else { 0x5a5a5a }, 255);
        if on { self.icon(&self.ic.check, x + 2.0, y + 5.0, 12.0, 0x141414); } else { self.rrect(x + 1.5, y + 4.5, x + 14.5, y + 17.5, 3.0, 0x1c1c1c, 255); }
        let w = self.text_w(&w16(label), F_BODY);
        self.text(Text { s: w16(label), font: F_BODY, r: (x + 24.0, y, x + 24.0 + w + 2.0, y + 22.0), color: if on { T1 } else { T2 }, right: false, spacing: false });
        if let Some(c) = click { self.hit((x - 4.0, y - 4.0, w + 32.0, 30.0), c); }
        w + 24.0
    }
    /// The wheel over an open card: its list scrolls (and the page under it doesn't). True when a card is open.
    pub(crate) fn card_wheel(&mut self, notches: f32) -> bool {
        let step = -(notches * 3.0).round() as i64;
        if let Some(l) = &mut self.lyr_find { l.first = (l.first as i64 + step).max(0) as usize; return true; }
        if let Some(t) = &mut self.tag_find { t.first = (t.first as i64 + step).max(0) as usize; return true; }
        self.find.is_some() || self.tags.is_some()
    }
}
