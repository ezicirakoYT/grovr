//! The two bars: the top bar (app menu, tabs, the page's count, sort, shuffle-library, search, settings, window
//! controls) and the play bar (cover, transport, title, love, rating, time, seek, shuffle, repeat, volume, panes).
use crate::*;
use library::List;

/// The play bar's geometry (DIPs), shared by drawing and hit-testing. Icons are (left x, centre y).
struct BarL {
    by: f32, tr_y: f32, prev_c: f32, pp_c: f32, next_c: f32,
    shuf: (f32, f32), rep: (f32, f32), dj: (f32, f32), heart: Option<(f32, f32)>, stars: Option<(f32, f32)>,
    title: (f32, f32, f32, f32), album: (f32, f32, f32, f32),
    seek_l: f32, seek_r: f32, sy: f32,
    /// elapsed and total either at the seek line's two ends, or together ("0:15 / 7:40") in one box
    t_ends: Option<((f32, f32), (f32, f32))>, t_both: Option<(f32, f32, f32)>,
    spk: (f32, f32), vol_l: f32, vol_r: f32, lyr: (f32, f32), q: (f32, f32), eq: (f32, f32),
}

impl App {
    /// Three layouts (RT_PLAYBAR=a|b|c while choosing): A transport centred above the seek line; B MusicBee's (title
    /// row with love, rating and time at its end, the seek line under it, kept to a reading width); C the seek line
    /// along the bar's top edge, one calm row below.
    fn bar_l(&self) -> BarL {
        let (w, h) = (self.w, self.h);
        let by = h - BAR;
        let cy = by + BAR / 2.0;
        // the right-hand group, from the right: equalizer, queue, lyrics, volume, speaker
        let eq = (w - 44.0, cy);
        let q = (eq.0 - 38.0, cy);
        let lyr = (q.0 - 38.0, cy);
        let vol_r = lyr.0 - 26.0;
        let vol_l = vol_r - 84.0;
        let spk = (vol_l - 38.0, cy);
        let tl = BAR + 18.0; // text starts after the cover
        match self.bar_style {
            0 => {
                // A: centred transport (shuffle, prev, play, next, repeat), the seek line under it
                let cx = w / 2.0;
                let tr_y = by + 27.0;
                let half = (w * 0.2).min(300.0);
                let (seek_l, seek_r, sy) = (cx - half, cx + half, by + 56.0);
                let stars_l = spk.0 - 30.0 - 83.0;
                let room = stars_l - 30.0 > seek_r + 70.0;
                let heart = if room { (stars_l - 30.0, cy) } else { (spk.0 - 40.0, cy) };
                let tx1 = cx - half - 70.0;
                BarL { by, tr_y, prev_c: cx - 46.0, pp_c: cx, next_c: cx + 46.0, shuf: (cx - 102.0, tr_y), rep: (cx + 82.0, tr_y), dj: (cx + 120.0, tr_y),
                    heart: Some(heart), stars: room.then_some((stars_l, cy)),
                    title: (tl, by + 17.0, tx1, by + 37.0), album: (tl, by + 36.0, tx1, by + 54.0),
                    seek_l, seek_r, sy, t_ends: Some(((seek_l - 60.0, seek_l - 12.0), (seek_r + 12.0, seek_r + 60.0))), t_both: None,
                    spk, vol_l, vol_r, lyr, q, eq }
            }
            2 => {
                // C: the seek line along the top edge, full width; transport centred; love, rating, time at the right
                let cx = w / 2.0;
                let tr_y = by + BAR / 2.0 + 2.0;
                let stars_l = spk.0 - 30.0 - 83.0;
                let room = stars_l - 30.0 - 100.0 > cx + 120.0;
                let heart_x = if room { stars_l - 30.0 } else { spk.0 - 40.0 };
                let tx1 = cx - 130.0;
                BarL { by, tr_y, prev_c: cx - 46.0, pp_c: cx, next_c: cx + 46.0, shuf: (cx - 102.0, tr_y), rep: (cx + 82.0, tr_y), dj: (cx + 120.0, tr_y),
                    heart: Some((heart_x, tr_y)), stars: room.then_some((stars_l, tr_y)),
                    title: (tl, by + 18.0, tx1, by + 38.0), album: (tl, by + 37.0, tx1, by + 55.0),
                    seek_l: 0.0, seek_r: w, sy: by + 1.5, t_ends: None, t_both: Some((heart_x - 112.0, heart_x - 16.0, tr_y)),
                    spk: (spk.0, tr_y), vol_l, vol_r, lyr: (lyr.0, tr_y), q: (q.0, tr_y), eq: (eq.0, tr_y) }
            }
            _ => {
                // B: MusicBee's: transport left, then the title row (love, rating, time at its end) and the seek line
                // under it, filling the width; shuffle and repeat lead the right-hand group
                let (prev_c, pp_c, next_c) = (BAR + 42.0, BAR + 92.0, BAR + 142.0);
                let rep = (spk.0 - 38.0, cy);
                let shuf = (rep.0 - 38.0, cy);
                let dj = (shuf.0 - 38.0, cy);
                let x0 = next_c + 40.0;
                let x1 = dj.0 - 44.0; // the block fills the width up to the right-hand group (MusicBee's sizing)
                let room = x1 - x0 > 440.0;
                let time_l = x1 - 84.0;
                let stars_l = time_l - 18.0 - 83.0;
                let heart_x = if room { stars_l - 28.0 } else { time_l - 30.0 };
                let ry = by + 23.0;
                BarL { by, tr_y: cy, prev_c, pp_c, next_c, shuf, rep, dj,
                    heart: Some((heart_x, ry)), stars: room.then_some((stars_l, ry)),
                    title: (x0, by + 13.0, heart_x - 16.0, by + 33.0), album: (x0, by + 32.0, x1, by + 50.0),
                    seek_l: x0, seek_r: x1, sy: by + 58.0, t_ends: None, t_both: Some((time_l, x1, ry)),
                    spk, vol_l, vol_r, lyr, q, eq }
            }
        }
    }
    pub(crate) fn seek_span(&self) -> (f32, f32) { let b = self.bar_l(); (b.seek_l, b.seek_r) }
    pub(crate) fn vol_span(&self) -> (f32, f32) { let b = self.bar_l(); (b.vol_l, b.vol_r) }
    pub(crate) fn bar_rect(&self) -> RECT {
        RECT { left: 0, top: ((self.h - BAR) * self.s).round() as i32, right: self.canvas.w as i32, bottom: self.canvas.h as i32 }
    }

    /// Just the play bar: what changes while music plays (redrawn alone 4× a second).
    pub(crate) unsafe fn render_bar(&mut self) {
        let bar_top = self.h - BAR;
        self.cuts.retain(|(r, _)| r.1 < bar_top); // the bar's own cut lines are noted again as it draws them
        if IsIconic(self.hwnd).as_bool() { return; }
        let t0 = Instant::now();
        let s = self.s;
        let b = self.bar_l();
        let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
        let bp = (BAR * s).round() as u32;
        let cur = self.cur();
        let tr = self.lib.track(cur);
        let al = self.lib.album(tr.album);
        // the track's own art (a single on a compilation carries its own): read on a thread, the album's cover meanwhile
        // and whenever the track carries none
        let have = self.playing_px.as_ref().map(|(k, p)| (*k, p.width()));
        if have != Some((cur, bp)) {
            let done = { let mut j = self.art_job.lock().unwrap(); if j.as_ref().map_or(false, |j| j.0 == cur && j.1 == bp) { j.take() } else { None } };
            let album_px = |a: &Self| al.cover.and_then(|c| std::fs::read(a.lib.cover_path(c)).ok()).and_then(|bytes| decode_at(&a.wic, &bytes, bp, bp));
            match done {
                Some((_, _, Some(px))) => self.playing_px = Some((cur, px)),
                Some((_, _, None)) => {
                    if have == Some((cur | crate::ART_WAIT, bp)) { if let Some(p) = &mut self.playing_px { p.0 = cur; } }
                    else { self.playing_px = album_px(self).map(|p| (cur, p)); }
                }
                None if self.art_req != (cur, bp) => {
                    self.art_req = (cur, bp);
                    if have != Some((cur | crate::ART_WAIT, bp)) { self.playing_px = album_px(self).map(|p| (cur | crate::ART_WAIT, p)); }
                    let (path, job, hwnd) = (self.lib.path(cur), self.art_job.clone(), self.hwnd.0 as isize);
                    let _ = std::thread::Builder::new().name("art".into()).spawn(move || unsafe {
                        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                        let px = CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
                            .and_then(|wic| crate::scan::art(&path).and_then(|b| decode_at(&wic, &b, bp, bp)));
                        *job.lock().unwrap() = Some((cur, bp, px));
                        let _ = PostMessageW(HWND(hwnd as _), crate::WM_ART, WPARAM(0), LPARAM(0));
                    });
                }
                None => {}
            }
        }
        let (loved, rating) = self.lib.user(cur);
        let len = tr.secs.max(1.0);
        let frac = (self.pos_s / len).clamp(0.0, 1.0);
        {
            let mut pm = self.pm();
            if let Some(r) = ts::Rect::from_ltrb(0.0, (b.by * s).round(), cw as f32, ch as f32) { pm.fill_rect(r, &paint(BAR_TONE, false), ts::Transform::identity(), None); }
            let sc = ts::Transform::from_scale(s, s);
            let line = |pm: &mut ts::PixmapMut, x0: f32, y0: f32, x1: f32, y1: f32, c: u32, wd: f32| {
                let mut pb = ts::PathBuilder::new(); pb.move_to(x0, y0); pb.line_to(x1, y1);
                if let Some(p) = pb.finish() { pm.stroke_path(&p, &paint(c, true), &ts::Stroke { width: wd, line_cap: ts::LineCap::Round, ..Default::default() }, sc, None); }
            };
            let knob = |pm: &mut ts::PixmapMut, x: f32, y: f32, c: u32| {
                if let Some(p) = ts::PathBuilder::from_circle(x, y, 6.0) { pm.fill_path(&p, &paint(BAR_TONE, true), ts::FillRule::Winding, sc, None); }
                if let Some(p) = ts::PathBuilder::from_circle(x, y, 5.0) { pm.stroke_path(&p, &paint(c, true), &ts::Stroke { width: 2.0, ..Default::default() }, sc, None); }
            };
            let ic = &self.ic;
            let act = |on: bool| if on { ICON_STRONG } else { ICON };
            draw_icon(&mut pm, &ic.prev, b.prev_c - 11.0, b.tr_y - 11.0, 22.0, ICON_STRONG, s);
            draw_icon(&mut pm, if self.playing { &ic.pause } else { &ic.play }, b.pp_c - 14.0, b.tr_y - 14.0, 28.0, ICON_STRONG, s);
            draw_icon(&mut pm, &ic.next, b.next_c - 11.0, b.tr_y - 11.0, 22.0, ICON_STRONG, s);
            if let Some((x, y)) = b.heart { draw_icon(&mut pm, if loved { &ic.heart_fill } else { &ic.heart }, x, y - 9.0, 18.0, act(loved), s); }
            if let Some((x, y)) = b.stars { for k in 0..5u8 { draw_icon(&mut pm, if k < rating { &ic.star_full } else { &ic.star_empty }, x + k as f32 * 17.0, y - 7.5, 15.0, ICON, s); } }
            // the seek line (the edge layout's is a flat 3-DIP band without a knob)
            let edge = self.bar_style == 2;
            let f = b.seek_l + (b.seek_r - b.seek_l) * frac;
            if edge {
                if let Some(r) = ts::Rect::from_ltrb(b.seek_l * s, (b.sy - 1.5) * s, b.seek_r * s, (b.sy + 1.5) * s) { pm.fill_rect(r, &paint(0x2a2a2a, false), ts::Transform::identity(), None); }
                if let Some(r) = ts::Rect::from_ltrb(b.seek_l * s, (b.sy - 1.5) * s, f.max(b.seek_l + 0.5) * s, (b.sy + 1.5) * s) { pm.fill_rect(r, &paint(T2, false), ts::Transform::identity(), None); }
            } else {
                line(&mut pm, b.seek_l, b.sy, b.seek_r, b.sy, 0x3a3a3a, 2.0);
                line(&mut pm, b.seek_l, b.sy, f, b.sy, T2, 2.0);
                knob(&mut pm, f, b.sy, T2);
            }
            draw_icon(&mut pm, &ic.shuffle, b.shuf.0, b.shuf.1 - 10.0, 20.0, act(self.shuffle), s);
            draw_icon(&mut pm, &ic.repeat, b.rep.0, b.rep.1 - 10.0, 20.0, act(self.repeat > 0), s);
            draw_icon(&mut pm, dj_icon(), b.dj.0, b.dj.1 - 10.0, 20.0, act(self.autodj), s);
            draw_icon(&mut pm, &ic.speaker, b.spk.0, b.spk.1 - 10.0, 20.0, if self.muted { 0x565656 } else { ICON }, s);
            let vy = b.spk.1;
            line(&mut pm, b.vol_l, vy, b.vol_r, vy, 0x3a3a3a, 2.0);
            let vf = b.vol_l + (b.vol_r - b.vol_l) * if self.muted { 0.0 } else { self.vol };
            line(&mut pm, b.vol_l, vy, vf, vy, ICON, 2.0);
            knob(&mut pm, vf, vy, ICON);
            draw_icon(&mut pm, &ic.lyrics, b.lyr.0, b.lyr.1 - 10.0, 20.0, act(self.pane == Some(Pane::Lyrics)), s);
            draw_icon(&mut pm, &ic.queue, b.q.0, b.q.1 - 10.0, 20.0, act(self.pane == Some(Pane::Queue)), s);
            draw_icon(&mut pm, &ic.eq, b.eq.0, b.eq.1 - 10.0, 20.0, act(self.pane == Some(Pane::Eq)), s);
        }
        match &self.playing_px {
            Some((_, img)) => blit(self.px(), cw, ch, img, 0, (b.by * s).round() as i32, 0, ch),
            None => self.rect(0.0, b.by, BAR, self.h, 0x1c1c1c),
        }
        if self.bar_style == 2 {
            // the edge seek line runs over the cover too
            let f = b.seek_l + (b.seek_r - b.seek_l) * frac;
            self.rect(0.0, b.sy - 1.5, BAR, b.sy + 1.5, 0x2a2a2a);
            if f > 0.0 { self.rect(0.0, b.sy - 1.5, f.min(BAR), b.sy + 1.5, T2); }
        }
        // title and album: a line too long for its box slides (rests 2.5 s, glides left at 30 DIP/s, the line repeating
        // after a gap, then rests again); one that fits stays put
        if self.marquee.0 != cur { self.marquee = (cur, Instant::now()); }
        let el = self.marquee.1.elapsed().as_secs_f32();
        let mut texts = Vec::new();
        let mut sliding = false;
        // an empty library (a first launch): no title, no times — nothing is loaded
        let nothing = self.lib.n_tracks == 0;
        let lines = if nothing { Vec::new() } else { vec![(format!("{} - {}", tr.artist, tr.title), F_BAR_TITLE, T1, b.title), (al.title.clone(), F_BODY, T2, b.album)] };
        for (line, font, color, bx) in lines {
            let w = w16(&line);
            let tw = self.text_w(&w, font);
            let room = bx.2 - bx.0;
            if tw <= room || room < 40.0 {
                texts.push(Text { s: w, font, r: (bx.0, bx.1, bx.2, bx.3), color, right: false, spacing: false });
                continue;
            }
            sliding = true;
            const REST: f32 = 2.5;
            const SPEED: f32 = 30.0;
            let period = tw + 48.0;
            let cycle = REST + period / SPEED;
            let t = el % cycle;
            // whole device pixels, so the line's cached image is reused as it moves
            let off = (((t - REST).max(0.0) * SPEED * s).round()) / s;
            self.text_clip_x = Some((bx.0, bx.2));
            let mut one = vec![
                Text { s: w.clone(), font, r: (bx.0 - off, bx.1, bx.0 - off + tw + 8.0, bx.3), color, right: false, spacing: false },
                Text { s: w, font, r: (bx.0 - off + period, bx.1, bx.0 - off + period + tw + 8.0, bx.3), color, right: false, spacing: false },
            ];
            let clip = self.text_clip.take();
            self.draw_texts_cached(&one);
            one.clear();
            self.text_clip = clip;
            self.text_clip_x = None;
        }
        // the slide ticks only while something slides
        if sliding { SetTimer(self.hwnd, 10, 33, None); } else { let _ = KillTimer(self.hwnd, 10); }
        if let Some(((a0, a1), (z0, z1))) = b.t_ends.filter(|_| !nothing) {
            texts.push(Text { s: w16(&fmt_time(self.pos_s)), font: F_SMALL, r: (a0, b.sy - 9.0, a1, b.sy + 9.0), color: T2, right: true, spacing: false });
            texts.push(Text { s: w16(&fmt_time(len)), font: F_SMALL, r: (z0, b.sy - 9.0, z1, b.sy + 9.0), color: T2, right: false, spacing: false });
        }
        if let Some((x0, x1, y)) = b.t_both.filter(|_| !nothing) {
            texts.push(Text { s: w16(&format!("{} / {}", fmt_time(self.pos_s), fmt_time(len))), font: F_BODY, r: (x0, y - 11.0, x1, y + 11.0), color: T2, right: true, spacing: false });
        }
        if self.repeat == 2 { texts.push(Text { s: w16("1"), font: F_BADGE, r: (b.rep.0 + 15.0, b.rep.1 - 16.0, b.rep.0 + 25.0, b.rep.1 - 4.0), color: T1, right: false, spacing: false }); }
        self.draw_texts(&texts);
        self.bar_ms = t0.elapsed().as_secs_f32() * 1000.0;
    }

    pub(crate) fn bar_hits(&mut self) {
        let b = self.bar_l();
        let w = self.w;
        self.hit((0.0, b.by, w, BAR), Click::Block);
        self.hit((b.prev_c - 16.0, b.tr_y - 16.0, 32.0, 32.0), Click::Prev);
        self.hit((b.pp_c - 18.0, b.tr_y - 18.0, 36.0, 36.0), Click::PlayPause);
        self.hit((b.next_c - 16.0, b.tr_y - 16.0, 32.0, 32.0), Click::Next);
        if let Some((x, y)) = b.heart { self.hit((x - 3.0, y - 12.0, 24.0, 24.0), Click::Heart); }
        if let Some((x, y)) = b.stars { for k in 0..5u8 { self.hit((x + k as f32 * 17.0 - 1.0, y - 10.0, 17.0, 20.0), Click::Star(k + 1)); } }
        // a generous target (the edge line's reaches a little above the bar)
        self.hit((b.seek_l - 10.0, b.sy - 12.0, b.seek_r - b.seek_l + 20.0, 24.0), Click::Seek);
        for (r, c) in [(b.shuf, Click::Shuffle), (b.rep, Click::Repeat), (b.dj, Click::AutoDj), (b.spk, Click::Mute), (b.lyr, Click::Lyrics), (b.q, Click::Queue), (b.eq, Click::EqPane)] {
            self.hit((r.0 - 4.0, r.1 - 14.0, 28.0, 28.0), c);
        }
        self.hit((b.vol_l - 8.0, b.spk.1 - 9.0, b.vol_r - b.vol_l + 16.0, 18.0), Click::Vol);
    }

    // ---------- the top bar

    fn count_label(&self) -> Option<String> {
        // typing a row to go to (Ctrl+G, or a click on the count): the count becomes the field
        if let Some(g) = &self.goto {
            let n = if self.tab == playlists::TAB { self.pl_len() } else { self.lib.count(match self.tab { 1 => List::Artists, 3 => List::Tracks, _ => List::Albums }) };
            return Some(format!("Go to {}{} of {}", String::from_utf16_lossy(g), if g.is_empty() { "#" } else { "" }, thousands(n)));
        }
        // "…" while a broad search is still counting
        let more = |l: List| if self.lib.building(Some(l)) { "…" } else { "" };
        match self.tab {
            0 => Some(format!("{}{} albums", thousands(self.lib.count(List::Albums) as usize), more(List::Albums))),
            2 => {
                let f = self.lib.folder(self.folder);
                let tr = format!("{} track{}", thousands(f.n_all), if f.n_all == 1 { "" } else { "s" });
                Some(if f.n_folders == 0 { tr } else { format!("{} folder{} · {tr}", thousands(f.n_folders), if f.n_folders == 1 { "" } else { "s" }) })
            }

            1 => Some(format!("{}{} artists", thousands(self.lib.count(List::Artists) as usize), more(List::Artists))),
            3 => Some(format!("{}{} tracks", thousands(self.lib.count(List::Tracks) as usize), more(List::Tracks))),
            playlists::TAB => Some(self.pl_count_label()),
            _ => None,
        }
    }
    fn has_sort(&self) -> bool { self.tab == 0 }

    /// A tab's label and font in the bar's look (RT_TABS while choosing: a caps, b caps with a line under the page
    /// shown, c pills, d the page's name large).
    fn tab_label(&self, k: usize) -> (Vec<u16>, usize, bool) {
        let (tab, name) = TABS[k];
        let on = tab == self.tab;
        match self.tab_style { 2 => (w16(name), F_SEMI, false), 3 => (w16(name), if on { F_SECTION } else { F_BODY }, false), _ => (w16(&name.to_uppercase()), F_TAB, true) }
    }
    pub(crate) unsafe fn measure_top(&mut self) {
        self.tab_x.clear();
        self.brand_w = self.text_w(&w16("Grovr"), F_BAR_TITLE);
        let mut x = match self.top_style { 0 => 52.0, 2 => 64.0, _ => 40.0 + self.brand_w + 26.0 };
        for k in 0..TABS.len() {
            let (s, f, _) = self.tab_label(k);
            let tw = self.text_w(&s, f);
            match self.tab_style {
                2 => { self.tab_x.push((x, x + tw + 28.0)); x += tw + 28.0 + 4.0; }
                3 => { self.tab_x.push((x, x + tw + 20.0)); x += tw + 20.0 + 4.0; }
                _ => { self.tab_x.push((x, x + tw + 20.0)); x += tw + 26.0; }
            }
        }
        let count = self.count_label().map(|c| self.text_w(&w16(&c), F_SMALL)).unwrap_or(0.0);
        self.head_w = (count, self.text_w(&w16("Sort"), F_SMALL), self.text_w(&w16(SORTS[self.sort]), F_SMALL), 0.0);
    }

    /// Search box (left, right) and whether the count fits beside the tabs.
    pub(crate) fn search_box(&self) -> (f32, f32, bool) {
        let right = self.w - 138.0 - 16.0;
        let tabs_end = self.tab_x.last().map(|t| t.1).unwrap_or(400.0);
        let sort = self.sort_w();
        let shuffle = 16.0;
        let with_count = tabs_end + 24.0 + self.head_w.0 + 32.0 + sort + shuffle;
        let l = (right - 380.0).max(with_count);
        if right - l >= 220.0 || self.head_w.0 == 0.0 { return (l.min(right - 120.0), right, self.head_w.0 > 0.0); }
        ((right - 380.0).max(tabs_end + 32.0 + sort + shuffle).min(right - 120.0), right, false)
    }
    /// Where a click opens the app menu: the mark (and its name, in style 1; the whole rail in style 2).
    pub(crate) fn logo_hit(&self) -> (f32, f32, f32, f32) { match self.top_style { 0 => (14.0, 0.0, 34.0, TOP), 2 => (0.0, 0.0, 56.0, TOP), _ => (12.0, 0.0, 30.0 + self.brand_w + 8.0, TOP) } }
    /// "Sort  Artist ⌄" as one block (none on pages without a sort).
    pub(crate) fn sort_w(&self) -> f32 { if self.has_sort() { self.head_w.1 + 6.0 + self.head_w.2 + 6.0 + 10.0 } else { 0.0 } }

    pub(crate) unsafe fn draw_top(&mut self, texts: &mut Vec<Text>) {
        let (w, h, s) = (self.w, self.h, self.s);
        let cw = self.canvas.w as f32;
        let (sl, sr, show_count) = self.search_box();
        let tabs_end = self.tab_x.last().map(|t| t.1).unwrap_or(400.0);
        let sort_r = sl - 22.0; // the sort block ends a little left of search
        {
            let mut pm = self.pm();
            let sc = ts::Transform::from_scale(s, s);
            // over the side pane (the page's own shadows are drawn with it, so a glide frame can move the page)
            let x0 = (self.content_w() * s).round();
            if x0 < cw {
                shadow(&mut pm, (TOP * s).round(), ((TOP + 12.0) * s).round(), x0, cw);
                shadow(&mut pm, ((h - BAR) * s).round(), ((h - BAR - 12.0) * s).round(), x0, cw);
            }
            if let Some(r) = ts::Rect::from_ltrb(0.0, 0.0, cw, (TOP * s).round()) { pm.fill_rect(r, &paint(BAR_TONE, false), ts::Transform::identity(), None); }
            // the left end: the bare mark, the mark with its name, or the mark in a darker rail
            if self.top_style == 2 { if let Some(r) = ts::Rect::from_ltrb(0.0, 0.0, 56.0 * s, (TOP * s).round()) { pm.fill_rect(r, &paint(if self.menu { 0x1a1a1a } else { 0x0c0c0c }, false), ts::Transform::identity(), None); } }
            if self.top_style == 1 { if let Some(r) = ts::Rect::from_ltrb(((40.0 + self.brand_w + 13.0) * s).round(), ((TY - 7.0) * s).round(), ((40.0 + self.brand_w + 13.0) * s).round() + 1.0, ((TY + 7.0) * s).round()) { pm.fill_rect(r, &paint(0x2a2a2a, false), ts::Transform::identity(), None); } }
            for (g, path) in &self.icon { pm.fill_path(path, &paint(*g, true), ts::FillRule::Winding, sc, None); }
            if self.has_sort() { draw_icon(&mut pm, &self.ic.chevron, sort_r - 10.0, TY - 4.0, 10.0, T2, s); }
        }
        if show_count { self.rect(tabs_end + 4.0, TY - 7.0, tabs_end + 5.0, TY + 7.0, 0x2a2a2a); } // hairline after the tabs
        for (k, hot) in [Hot::Min, Hot::Max, Hot::Close].iter().enumerate() {
            let (bx, cx) = (w - 138.0 + k as f32 * 46.0, w - 138.0 + k as f32 * 46.0 + 23.0);
            if self.hot == *hot { self.rect(bx, 0.0, bx + 46.0, TOP, if *hot == Hot::Close { 0xc42b1c } else { 0x1f1f1f }); }
            let gc = if self.hot == *hot { 0xffffff } else { ICON };
            let mut pm = self.pm();
            let sc = ts::Transform::from_scale(s, s);
            let st = ts::Stroke { width: 1.0, line_cap: ts::LineCap::Round, ..Default::default() };
            let mut pb = ts::PathBuilder::new();
            match hot {
                Hot::Min => { pb.move_to(cx - 5.0, TY + 0.5); pb.line_to(cx + 5.0, TY + 0.5); }
                Hot::Max => pb.push_rect(ts::Rect::from_ltrb(cx - 5.0, TY - 4.5, cx + 5.0, TY + 5.5).unwrap()),
                _ => { pb.move_to(cx - 5.0, TY - 5.0); pb.line_to(cx + 5.0, TY + 5.0); pb.move_to(cx - 5.0, TY + 5.0); pb.line_to(cx + 5.0, TY - 5.0); }
            }
            if let Some(p) = pb.finish() { pm.stroke_path(&p, &paint(gc, true), &st, sc, None); }
        }
        self.draw_search(Some(texts));
        if self.top_style == 1 { texts.push(Text { s: w16("Grovr"), font: F_BAR_TITLE, r: (40.0, 0.0, 40.0 + self.brand_w + 4.0, TOP), color: T1, right: false, spacing: false }); }
        for k in 0..TABS.len() {
            let (label, font, spaced) = self.tab_label(k);
            let on = TABS[k].0 == self.tab;
            let (a, b) = self.tab_x[k];
            let tw = self.text_w(&label, font);
            match self.tab_style {
                2 => {
                    if on { self.rrect(a, TY - 13.0, b, TY + 13.0, 13.0, 0x262626, 255); }
                    texts.push(Text { s: label, font, r: (a, 0.0, b, TOP), color: if on { T1 } else { T2 }, right: false, spacing: false }.centered(tw));
                }
                3 => texts.push(Text { s: label, font, r: (a + 10.0, if on { -1.0 } else { 1.0 }, b + 10.0, TOP), color: if on { T1 } else { T3 }, right: false, spacing: false }),
                _ => {
                    if on && self.tab_style == 1 { self.rrect(a + 10.0, TOP - 3.0, a + 10.0 + tw, TOP - 1.0, 1.0, T1, 255); }
                    texts.push(Text { s: label, font, r: (a + 10.0, 0.0, b + 10.0, TOP), color: if on { T1 } else { T3 }, right: false, spacing: spaced });
                }
            }
        }
        // the page's count after the tabs, the sort control before shuffle (and the measuring readout between them)
        let count_r = tabs_end + 24.0 + self.head_w.0;
        if let (true, Some(c)) = (show_count, self.count_label()) {
            texts.push(Text { s: w16(&c), font: F_SMALL, r: (tabs_end + 22.0, 0.0, count_r + 4.0, TOP), color: if self.goto.is_some() { T1 } else { T2 }, right: false, spacing: false });
            if self.goto.is_some() { self.rect(count_r + 6.0, TY - 7.0, count_r + 7.0, TY + 7.0, T1); } // its caret
        }
        let sort_l = sort_r - self.sort_w();
        if let Some(st) = &self.stats { texts.push(Text { s: st.clone(), font: F_SMALL, r: (if show_count { count_r + 20.0 } else { tabs_end + 22.0 }, 0.0, sort_l - 16.0, TOP), color: 0x5a5a5a, right: false, spacing: false }); }
        if self.has_sort() {
            let art_r = sort_r - 16.0;
            texts.push(Text { s: w16(SORTS[self.sort]), font: F_SMALL, r: (art_r - self.head_w.2 - 4.0, 0.0, art_r, TOP), color: T2, right: true, spacing: false });
            texts.push(Text { s: w16("Sort"), font: F_SMALL, r: (sort_l - 4.0, 0.0, sort_l + self.head_w.1, TOP), color: T3, right: true, spacing: false });
        }
        // what the pointer can do up here (the rest of the bar drags the window)
        self.hit((0.0, 0.0, w, TOP), Click::Block);
        self.hit(self.logo_hit(), Click::AppMenu);
        if show_count && self.tab != 2 { self.hit((tabs_end + 16.0, 4.0, count_r - tabs_end - 8.0, TOP - 8.0), Click::Goto); } // the count: click to go to a row
        for k in 0..self.tab_x.len() { let (a, b) = self.tab_x[k]; self.hit((a, 0.0, b - a, TOP), Click::Tab(TABS[k].0)); }
        if self.has_sort() { self.hit((sort_l - 8.0, 4.0, self.sort_w() + 12.0, TOP - 8.0), Click::Sort); }
        self.hit((sl, TY - 13.0, sr - sl, 26.0), Click::Search);
        if !self.query.is_empty() { self.hit((sr - 30.0, TY - 13.0, 30.0, 26.0), Click::SearchClear); }
    }

    // ---------- the pointer over the bars

    pub(crate) fn win_button(&self, x: f32, y: f32) -> Option<Hot> {
        if y >= TOP || self.menu || self.main_drop() { return None; }
        if x >= self.w - 46.0 { Some(Hot::Close) } else if x >= self.w - 92.0 { Some(Hot::Max) } else if x >= self.w - 138.0 { Some(Hot::Min) } else { None }
    }
    pub(crate) fn hover(&self, x: f32, y: f32) -> Hot {
        if self.main_drop() { return self.drop_item_at(x, y).map(Hot::Drop).unwrap_or(Hot::None); }
        if self.menu { return self.menu_item_at(x, y).map(Hot::Menu).unwrap_or(Hot::None); }
        if self.ctx.is_some() { return self.ctx_item_at(x, y).map(Hot::Ctx).unwrap_or(Hot::None); }
        if self.sug_visible() && self.in_sug_panel(x, y) { return self.sug_at(x, y).map(Hot::Sug).unwrap_or(Hot::None); }
        self.win_button(x, y).unwrap_or(Hot::None)
    }

    pub(crate) unsafe fn nchittest(&self, sx: i32, sy: i32) -> LRESULT {
        let mut p = POINT { x: sx, y: sy };
        let _ = ScreenToClient(self.hwnd, &mut p);
        let (x, y) = (p.x as f32 / self.s, p.y as f32 / self.s);
        // something you drag (a scrollbar thumb at the window's edge, the seek and volume lines) wins over the resize
        // border: grabbing the Tracks scrollbar's thumb started a window resize, so nothing moved until release
        if matches!(self.click_at(x, y), Some(Click::Thumb(_) | Click::Seek | Click::Vol | Click::EqBand(_))) { return LRESULT(HTCLIENT as isize); }
        if !IsZoomed(self.hwnd).as_bool() {
            let (l, r, t, b) = (x < EDGE, x >= self.w - EDGE, y < EDGE, y >= self.h - EDGE);
            let ht = match (l, r, t, b) {
                (true, _, true, _) => HTTOPLEFT, (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT, (_, true, _, true) => HTBOTTOMRIGHT,
                (true, ..) => HTLEFT, (_, true, ..) => HTRIGHT, (_, _, true, _) => HTTOP, (.., true) => HTBOTTOM,
                _ => HTNOWHERE,
            };
            if ht != HTNOWHERE { return LRESULT(ht as isize); }
        }
        // (with a menu or dropdown open the bar is all ours: a click there closes it)
        if y < TOP && !self.menu && !self.main_drop() {
            // empty stretches of the top bar move the window; every control (and the window buttons) is ours
            let control = self.win_button(x, y).is_some() || matches!(self.click_at(x, y), Some(c) if c != Click::Block);
            return LRESULT(if control { HTCLIENT } else { HTCAPTION } as isize);
        }
        LRESULT(HTCLIENT as isize)
    }
}

/// Auto DJ's mark: an endless loop (∞), the mix that never ends.
fn dj_icon() -> &'static crate::icons::Icon {
    static I: std::sync::OnceLock<crate::icons::Icon> = std::sync::OnceLock::new();
    I.get_or_init(|| crate::icons::stroke("M12 12c-1.8-2.3-3.3-3.5-5-3.5a3.5 3.5 0 0 0 0 7c1.7 0 3.2-1.2 5-3.5s3.3-3.5 5-3.5a3.5 3.5 0 0 1 0 7c-1.7 0-3.2-1.2-5-3.5z", 1.6, 24.0))
}
