//! Tooltips: a small dark balloon, its tail pointing at what the pointer rests on, after it has rested there a
//! moment (half a second; moving on to the next thing while one shows, a tenth of that, as Windows does). Every icon
//! button says what it does and how it stands ("Repeat: all", "Volume 62%"), with its key when it has one; a title,
//! name or album cut short with "…" shows in full.
//!
//! The balloon is the last thing a full frame draws. Its shape is kept as a picture of its own: the play bar,
//! which redraws itself alone while music plays, puts back the part of it that falls on the bar (`bar_frame`), so
//! the bar never paints over it. Anything else that moves the page (the wheel, a click, a key) hides it first.
use crate::*;

/// The pointer has rested: show what's under it (timer 13).
pub(crate) const TIP_TIMER: usize = 13;
/// How long the pointer rests before a tooltip shows, and before the next one once one has shown (ms).
pub(crate) const TIP_DELAY: u32 = 500;
const TIP_AGAIN: u32 = 60;
const PAD_X: f32 = 9.0;
const BOX_H: f32 = 24.0;
const TAIL: f32 = 7.0;
const RAD: f32 = 6.0;
const MARGIN: f32 = 8.0; // around the box in its picture: the shadow's room

/// A tooltip on show.
pub(crate) struct Tip {
    pub text: String,
    /// What it points at (DIPs): the pointer leaving it hides the tooltip.
    pub anchor: (f32, f32, f32, f32),
    /// The box (DIPs), and its picture (shadow, box and tail) with where that goes (device pixels).
    bx: (f32, f32, f32, f32),
    img: ts::Pixmap,
    at: (i32, i32),
}

impl App {
    /// What an icon button says (None: it has no tooltip).
    fn tip_text(&self, c: Click) -> Option<String> {
        let dj = |d: &Dj| match d { Dj::Similar => "similar to what's playing".to_string(), Dj::Library => "whole library".into(), Dj::Genre(g) => format!("genre: {g}"), Dj::Search(q) => format!("search: {q}") };
        Some(match c {
            Click::Prev => "Previous (Ctrl+←)".into(),
            Click::PlayPause => if self.playing { "Pause (Space)" } else { "Play (Space)" }.into(),
            Click::Next => "Next (Ctrl+→)".into(),
            Click::Heart => if self.lib.user(self.cur()).0 { "Loved: click to unlove" } else { "Love" }.into(),
            Click::Star(n) => format!("Rate {n} star{}", if n == 1 { "" } else { "s" }),
            Click::Mute => if self.muted { "Unmute" } else { "Mute" }.into(),
            Click::Vol => if self.muted { "Volume (muted)".into() } else { format!("Volume {}%", (self.vol * 100.0).round()) },
            Click::Shuffle => format!("Shuffle: {}", if self.shuffle { "on" } else { "off" }),
            Click::Repeat => ["Repeat: off", "Repeat: all", "Repeat: one"][self.repeat.min(2) as usize].into(),
            Click::AutoDj => if self.autodj { format!("Auto DJ: {}", dj(&self.dj)) } else { "Auto DJ: off (right-click to choose the mix)".into() },
            Click::Lyrics => "Lyrics".into(),
            Click::Queue => "Queue".into(),
            Click::EqPane => "Equalizer".into(),
            Click::AppMenu => "Menu".into(),
            Click::SearchClear => "Clear search (Esc)".into(),
            Click::RecentDel(_) => "Remove from recent searches".into(),
            Click::Goto => "Go to row (Ctrl+G)".into(),
            Click::SideClose | Click::PanelClose => "Close".into(),
            Click::PanelPlay(_) => "Play album".into(),
            Click::ArtistPlay(_) => "Play artist".into(),
            Click::GenrePlay(_) => "Play genre".into(),
            _ => return None,
        })
    }

    /// What the pointer is on, if it has a tooltip: (text, what it points at, tail x).
    fn tip_target(&self, x: f32, y: f32) -> Option<(String, (f32, f32, f32, f32), f32)> {
        // nothing while a menu, the search's suggestions or the tag editor is open (they cover what's under them)
        if self.menu || self.ctx.is_some() || self.tags.is_some() || self.sug_visible() || self.drag.is_some() { return None; }
        let inside = |r: &(f32, f32, f32, f32)| x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3;
        let mid = |r: (f32, f32, f32, f32)| r.0 + r.2 / 2.0;
        if let Some(h) = self.win_button(x, y) {
            let (t, i) = match h { Hot::Min => ("Minimize", 3.0), Hot::Max => (if unsafe { IsZoomed(self.hwnd).as_bool() } { "Restore down" } else { "Maximize" }, 2.0), _ => ("Close", 1.0) };
            let r = (self.w - 46.0 * i, 0.0, 46.0, TOP);
            return Some((t.into(), r, mid(r)));
        }
        // the topmost control under the pointer: the bars, panes and menus, then the page under them
        let top = self.hits.iter().rev().find(|(r, _)| inside(r)).or_else(|| self.page_hits.iter().rev().find(|(r, _)| inside(r)));
        if let Some(&(r, c)) = top { if let Some(t) = self.tip_text(c) { return Some((t, r, mid(r))); } }
        // a cut-short line: the bars' and panes' first, the page's only where nothing covers it
        let line = |cuts: &Vec<((f32, f32, f32, f32), Vec<u16>)>| cuts.iter().rev().find(|(r, _)| x >= r.0 && x < r.2 && y >= r.1 && y < r.3).map(|(r, s)| {
            let cy = (r.1 + r.3) / 2.0;
            (String::from_utf16_lossy(s), (r.0, cy - 9.0, r.2 - r.0, 18.0), x.clamp(r.0 + 6.0, r.2 - 6.0))
        });
        if let Some(t) = line(&self.cuts) { return Some(t); }
        if self.hits.iter().any(|(r, _)| inside(r)) || y < TOP || y >= self.h - BAR || x >= self.content_w() { return None; }
        line(&self.page_cuts)
    }

    /// The pointer moved (not dragging). Starts the wait for a tooltip; a tooltip showing stays while the pointer is
    /// on what it points at and goes once it leaves. True: the frame must be redrawn (one went).
    pub(crate) unsafe fn tip_move(&mut self, x: f32, y: f32) -> bool {
        if (x, y) == self.tip_pt { return false; }
        self.tip_pt = (x, y);
        if let Some(t) = &self.tip {
            let a = t.anchor;
            if x >= a.0 && x < a.0 + a.2 && y >= a.1 && y < a.1 + a.3 { return false; }
            self.tip = None;
            self.tip_gone = Some(Instant::now());
            let _ = SetTimer(self.hwnd, TIP_TIMER, TIP_AGAIN, None);
            let _ = self.render();
            return true;
        }
        let again = self.tip_gone.is_some_and(|t| t.elapsed().as_millis() < 600);
        let _ = SetTimer(self.hwnd, TIP_TIMER, if again { TIP_AGAIN } else { TIP_DELAY }, None);
        false
    }

    /// The pointer has rested (timer 13): the tooltip for what's under it. True: shown (the frame was redrawn).
    pub(crate) unsafe fn tip_fire(&mut self) -> bool {
        let _ = KillTimer(self.hwnd, TIP_TIMER);
        let (x, y) = self.tip_pt;
        if self.tip.is_some() || !self.tracking { return false; }
        let Some((text, anchor, tx)) = self.tip_target(x, y) else { return false };
        self.tip = Some(self.tip_make(text, anchor, tx));
        let _ = self.render();
        true
    }

    /// Hides the tooltip (a click, the wheel, a key, the pointer leaving the window). True: the frame was redrawn.
    pub(crate) unsafe fn tip_hide(&mut self) -> bool {
        let _ = KillTimer(self.hwnd, TIP_TIMER);
        if self.tip.take().is_none() { return false; }
        self.tip_gone = None;
        let _ = self.render();
        true
    }

    /// Lays out the balloon: under what it points at (above it in the play bar, or where there's no room below),
    /// inside the window, its tail on the pointed-at spot.
    fn tip_make(&self, text: String, anchor: (f32, f32, f32, f32), tx: f32) -> Tip {
        let s = self.s;
        let tw = unsafe { self.text_w(&w16(&text), F_SMALL12) };
        let bw = (tw + 2.0 * PAD_X).ceil().min(self.w - 8.0);
        let (top, bottom) = (anchor.1, anchor.1 + anchor.3);
        let below_y = bottom + 2.0 + TAIL;
        let below = top < self.h - BAR && below_y + BOX_H <= if top < TOP { self.h } else { self.h - BAR } - 4.0;
        let by = if below { below_y } else { top - 2.0 - TAIL - BOX_H };
        let bx = (tx - bw / 2.0).clamp(4.0, (self.w - 4.0 - bw).max(4.0));
        // the picture: the box with its tail and shadow, in device pixels
        let (pw, ph) = (((bw + 2.0 * MARGIN) * s).ceil() as u32, ((BOX_H + TAIL + 2.0 * MARGIN) * s).ceil() as u32);
        let mut img = ts::Pixmap::new(pw.max(1), ph.max(1)).unwrap();
        let ox = ((bx - MARGIN) * s).round();
        let oy = ((if below { by - TAIL } else { by } - MARGIN) * s).round();
        let (l, t) = (bx * s - ox, by * s - oy);
        let (r, b) = (l + bw * s, t + BOX_H * s);
        let (rad, tail, half) = (RAD * s, TAIL * s, 6.0 * s);
        let tip_x = (tx * s - ox).clamp(l + rad, r - rad);
        let base = tip_x.clamp(l + rad + half, r - rad - half);
        let mut pb = ts::PathBuilder::new();
        pb.move_to(l + rad, t);
        if below { pb.line_to(base - half, t); pb.line_to(tip_x, t - tail); pb.line_to(base + half, t); }
        pb.line_to(r - rad, t); pb.quad_to(r, t, r, t + rad);
        pb.line_to(r, b - rad); pb.quad_to(r, b, r - rad, b);
        if !below { pb.line_to(base + half, b); pb.line_to(tip_x, b + tail); pb.line_to(base - half, b); }
        pb.line_to(l + rad, b); pb.quad_to(l, b, l, b - rad);
        pb.line_to(l, t + rad); pb.quad_to(l, t, l + rad, t);
        pb.close();
        if let Some(path) = pb.finish() {
            let mut pm = img.as_mut();
            // a soft shadow: the outline widened in steps, faint, a little lower
            let down = ts::Transform::from_translate(0.0, 1.5 * s);
            for k in (1..=3).rev() {
                let stroke = ts::Stroke { width: 2.0 * k as f32 * s, line_join: ts::LineJoin::Round, ..Default::default() };
                pm.stroke_path(&path, &painta(0x000000, 30), &stroke, down, None);
            }
            pm.fill_path(&path, &painta(0x000000, 90), ts::FillRule::Winding, down, None);
            pm.fill_path(&path, &paint(0x262626, true), ts::FillRule::Winding, ts::Transform::identity(), None);
            pm.stroke_path(&path, &paint(0x3e3e3e, true), &ts::Stroke { width: s.max(1.0), ..Default::default() }, ts::Transform::identity(), None);
        }
        Tip { text, anchor, bx: (bx, by, bx + bw, by + BOX_H), img, at: (ox as i32, oy as i32) }
    }

    /// Draws the tooltip, only its rows from `y0` DIPs down (all of it: 0).
    pub(crate) unsafe fn draw_tip(&mut self, y0: f32) {
        let Some(t) = &self.tip else { return };
        let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
        let dst = std::slice::from_raw_parts_mut(self.canvas.bits, (cw * ch * 4) as usize);
        composite(dst, cw, ch, &t.img, t.at.0, t.at.1, (y0 * self.s).floor() as i32, ch);
        let (bx, s) = (t.bx, w16(&t.text));
        let clip = self.text_clip.replace((y0.max(0.0), self.h));
        let texts = [Text { s, font: F_SMALL12, r: (bx.0 + PAD_X, bx.1, bx.2 - PAD_X + 1.0, bx.3), color: T1, right: false, spacing: false }];
        if self.live { self.draw_texts(&texts); } else { self.draw_texts_cached(&texts); } // not flush: its own line isn't a cut one
        self.text_clip = clip;
    }

    /// The play bar redrawn alone (a playback tick, the seek or volume being dragged), the tooltip's part on it put
    /// back.
    pub(crate) unsafe fn bar_frame(&mut self) {
        self.render_bar();
        if self.tip.as_ref().is_some_and(|t| t.bx.3 + TAIL >= self.h - BAR || t.anchor.1 >= self.h - BAR) { self.draw_tip(self.h - BAR); }
    }

    /// Notes the lines a layer drew cut short (wider than their box), for their tooltips. Wrapped text (lyrics, a
    /// bio) isn't cut, only folded.
    pub(crate) unsafe fn note_cuts(&mut self, texts: &[Text]) {
        for t in texts {
            if matches!(t.font, F_BIO | F_LYRIC | F_LYRIC_C) || t.s.is_empty() || t.r.2 - t.r.0 < 8.0 { continue; }
            if self.text_w(&t.s, t.font) > t.r.2 - t.r.0 + 0.5 {
                let r = (t.r.0, t.r.1, t.r.2, t.r.3);
                if self.paging { self.page_cuts.push((r, t.s.clone())) } else { self.cuts.push((r, t.s.clone())) }
            }
        }
    }
}
