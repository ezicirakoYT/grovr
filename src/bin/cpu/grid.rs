//! The album grid and its inline panel (opened below the clicked cover's row), shared by the Albums and Folders tabs
//! and the artist page. Virtualized and exact at any size: vertical positions are 128-bit fixed point (1/256 device
//! pixel, `Fx`), rows are found by integer division, and only the ranks on screen are fetched from the library.
use crate::*;
use library::List;

#[derive(Clone, Copy)]
pub enum Item { Disc(u16), Track(u64) }
/// The open album's panel: x and width in DIPs; its top in content coordinates.
pub struct PanelGeo { pub album: u64, pub x: f32, pub top: Fx, pub w: f32, pub h: f32, pub col_w: f32, pub cols: u64, pub per: u64, pub n_items: u64, pub segs: Vec<Seg>, pub tile_cx: f32 }
/// A run of the panel's items: a disc's header (multi-disc albums) at item g0, then its n tracks (album positions t0..).
#[derive(Clone, Copy)]
pub struct Seg { pub g0: u64, pub hdr: bool, pub disc: u16, pub t0: u64, pub n: u64 }
impl PanelGeo {
    /// Item g: a disc header, or the track at that album position (returned as its position).
    pub fn item(&self, g: u64) -> Item {
        for s in &self.segs {
            let end = s.g0 + s.hdr as u64 + s.n;
            if g < end { return if s.hdr && g == s.g0 { Item::Disc(s.disc) } else { Item::Track(s.t0 + g - s.g0 - s.hdr as u64) }; }
        }
        Item::Track(g)
    }
    /// How far below its column's top item g sits (items `start`.. are in that column), in DIPs.
    pub fn y_off(&self, start: u64, g: u64) -> f64 {
        let hdrs = self.segs.iter().filter(|s| s.hdr && s.g0 >= start && s.g0 < g).count() as f64;
        (g - start) as f64 * ROW_H as f64 + hdrs * (DISC_H - ROW_H) as f64
    }
}
pub struct Grid {
    pub list: List, pub n: u64, pub x: f32, pub y0: Fx, pub cols: u64, pub tw: f32, pub th: f32, pub gap_x: f32,
    pub step: Fx, // one row of covers plus the gap under it
    pub panel: Option<(u64, PanelGeo)>, // the row the panel follows, and the panel
    pub shift: Fx, // how much the rows after the panel move down
    pub bottom: Fx,
    /// Added to its tiles' ranks in their clicks (Home: which row a tile is in).
    pub tag: u64,
}
/// What the second line under a cover says.
#[derive(Clone, Copy, PartialEq)]
pub enum Sub { ArtistYear, Year }
/// The visible band of a scrolling area (DIPs on screen) and its scroll position (content coordinates).
#[derive(Clone, Copy)]
pub struct View { pub top: f32, pub bottom: f32, pub pos: Fx, pub s: f32 }
impl View {
    /// Text is drawn only when it fits wholly inside the view: nothing is ever cut in half by a bar.
    pub fn inside(&self, t: f32, b: f32) -> bool { t >= self.top && b <= self.bottom }
    /// Where a content position is on screen (DIPs). Only called for things near the view, so it is small and exact.
    /// The view's top is snapped to a device pixel first and the scrolled distance (exact, in 1/256 px) added in pixels:
    /// a row is always on the same pixel row for the same position, however the view got there.
    pub fn y(&self, v: Fx) -> f32 {
        // whole device pixels, rounded once in integers (half up): the same content position always lands on the same
        // pixel row, whatever the scroll — a glide frame's moved pixels then match a fresh frame exactly
        let top_px = (self.top * self.s).round() as Fx;
        let px = top_px + (v - self.pos + FX / 2).div_euclid(FX);
        (px as f64 / self.s as f64) as f32
    }
    /// The content positions the view covers, widened by `margin` DIPs.
    pub fn span(&self, margin: f32) -> (Fx, Fx) {
        let m = (margin as f64 * self.s as f64 * FX as f64) as Fx;
        (self.pos - m, self.pos + ((self.bottom - self.top) as f64 * self.s as f64 * FX as f64) as Fx + m)
    }
}

impl Grid {
    /// Top of row r (content coordinates).
    pub fn row_y(&self, r: u64) -> Fx {
        let base = self.y0 + r as Fx * self.step;
        match &self.panel { Some((pr, _)) if r > *pr => base + self.shift, _ => base }
    }
    /// The rows that touch [a, b) (content coordinates), as a half-open range.
    pub fn rows_in(&self, a: Fx, b: Fx) -> (u64, u64) {
        let rows = self.n.div_ceil(self.cols) as Fx;
        if rows == 0 || self.step <= 0 { return (0, 0); }
        let row_at = |y: Fx| -> Fx {
            let r = (y - self.y0).div_euclid(self.step);
            match &self.panel {
                Some((pr, _)) if r > *pr as Fx => ((y - self.y0 - self.shift).div_euclid(self.step)).max(*pr as Fx),
                _ => r,
            }
        };
        let r0 = row_at(a).clamp(0, rows - 1);
        let r1 = (row_at(b) + 1).clamp(0, rows);
        (r0 as u64, r1.max(r0) as u64)
    }
}

impl App {
    pub(crate) fn panel_geo(&self, album: u64, x: f32, top: Fx, w: f32, tile_cx: f32) -> PanelGeo {
        let inner = w - 2.0 * P_PAD_X;
        let fit = (((inner + COL_GAP) / (COL_MIN + COL_GAP)).floor() as usize).max(1).min(((inner + COL_GAP) / (COL_W * 0.75 + COL_GAP)).floor().max(1.0) as usize);
        // a short album stays in one column (two tracks split over two columns left both titles cut): at most one
        // column per 8 tracks, and never more than fit
        let a = self.lib.album(album);
        let cols = fit.min((a.n_tracks as usize).div_ceil(8).max(1));
        let col_w = (inner - (cols as f32 - 1.0) * COL_GAP) / cols as f32;
        // the items as segments (no per-track work: this runs every frame, and an album can hold millions of tracks)
        let segs: Vec<Seg> = if a.multi_disc {
            let (mut g, mut t0) = (0u64, 0u64);
            self.lib.album_discs(album).iter().map(|&(disc, n)| { let s = Seg { g0: g, hdr: true, disc, t0, n }; g += n + 1; t0 += n; s }).collect()
        } else { vec![Seg { g0: 0, hdr: false, disc: 0, t0: 0, n: a.n_tracks }] };
        let n_items: u64 = segs.iter().map(|s| s.n + s.hdr as u64).sum();
        // balanced columns (CSS columns)
        let per = n_items.div_ceil(cols as u64).max(1);
        let mut geo = PanelGeo { album, x, top, w, h: 0.0, col_w, cols: cols as u64, per, n_items, segs, tile_cx };
        let list_h = (0..cols as u64).map(|c| c * per).filter(|&st| st < n_items).map(|st| geo.y_off(st, (st + per).min(n_items))).fold(0.0, f64::max);
        geo.h = (P_PAD_TOP + P_HEADER + P_LIST_GAP + P_PAD_BOTTOM) as f64 as f32 + list_h as f32;
        geo
    }

    /// The grid of a list `w` wide at x, starting at content position y0, with the open album's panel after its row.
    pub(crate) fn grid(&self, list: List, x: f32, y0: Fx, w: f32, min: f32, gap_x: f32, gap_y: f32, open: Option<u64>) -> Grid {
        let n = self.lib.count(list);
        let cols = (((w + gap_x) / (min + gap_x)).floor() as u64).max(1);
        let tw = (w - (cols as f32 - 1.0) * gap_x) / cols as f32;
        let th = tw + 48.0;
        let step = self.fx(th + gap_y);
        let mut g = Grid { list, n, x, y0, cols, tw, th, gap_x, step, panel: None, shift: 0, bottom: y0, tag: 0 };
        if let Some((o, rank)) = open.and_then(|o| self.lib.rank(list, o).map(|r| (o, r))) {
            let (row, col) = (rank / cols, rank % cols);
            // the mockup: margin-top -8 on the panel, grid gap 26 → the panel starts 18 below its row
            let top = g.row_y(row) + self.fx(th + gap_y - 8.0);
            let p = self.panel_geo(o, x, top, w, x + col as f32 * (tw + gap_x) + tw / 2.0);
            g.shift = top + self.fx(p.h + gap_y) - g.row_y(row + 1);
            g.panel = Some((row, p));
        }
        let rows = n.div_ceil(cols);
        g.bottom = if rows == 0 { y0 } else { g.row_y(rows - 1) + self.fx(th) };
        // a panel under the last row reaches past it: the page must scroll that far too
        if let Some((_, p)) = &g.panel { g.bottom = g.bottom.max(p.top + self.fx(p.h)); }
        g
    }

    /// The albums whose covers a frame of this grid draws (in view, and new in a glide frame's strip).
    pub(crate) fn grid_shown(&self, g: &Grid, v: View) -> Vec<u64> {
        let (a, b) = v.span(g.th + GAP_Y);
        let (r0, r1) = g.rows_in(a, b);
        self.shown_among(g, v, r0, &self.lib.ids(g.list, r0 * g.cols, (r1 * g.cols).min(g.n)))
    }
    /// The same, given the ids of rows r0.. (draw_grid has them already).
    fn shown_among(&self, g: &Grid, v: View, r0: u64, ids: &[u64]) -> Vec<u64> {
        ids.iter().enumerate().filter(|&(k, _)| {
            let y = v.y(g.row_y((r0 * g.cols + k as u64) / g.cols));
            !(y >= v.bottom || y + g.th <= v.top) && self.fresh(y - 6.0, y + g.th + 6.0)
        }).map(|(_, &al)| al).collect()
    }

    /// Covers (exact size, or a quiet placeholder when an album has no art), their two lines of text, the open panel.
    /// Only the rows in view are fetched; the rows just outside are queued for decoding while idle.
    pub(crate) unsafe fn draw_grid(&mut self, g: &Grid, v: View, sub: Sub) {
        let s = self.s;
        let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
        let (gy0, gy1) = self.clip_px(v.top, v.bottom);
        let tile_px = (g.tw * s).round() as u32;
        self.prefetch_px = tile_px;
        let (a, b) = v.span(g.th + GAP_Y);
        let (r0, r1) = g.rows_in(a, b);
        let ids = self.lib.ids(g.list, r0 * g.cols, (r1 * g.cols).min(g.n));
        self.album_list = Some(g.list); // what a Shift-click's range of albums is read from
        // the covers this frame draws, decoded together
        let shown = self.shown_among(g, v, r0, &ids);
        self.prepare_tiles(&shown, tile_px);
        for (k, &al) in ids.iter().enumerate() {
            let rank = r0 * g.cols + k as u64;
            let (row, col) = (rank / g.cols, rank % g.cols);
            let (x, y) = (g.x + col as f32 * (g.tw + g.gap_x), v.y(g.row_y(row)));
            if y >= v.bottom || y + g.th <= v.top {
                // just outside the view: prepare its cover while idle
                if self.lib.album(al).cover.is_some() {
                    match self.tiles.get_mut(&al) { Some(c) if c.img.width() == tile_px && !c.draft => c.used = self.frame, _ => self.prefetch.push(al) }
                }
                continue;
            }
            self.hit((x, y, g.tw, g.th), Click::Tile(al, rank | g.tag));
            // in a glide frame, a tile wholly outside the strip is already on screen (moved there with the pixels)
            if !self.fresh(y - 6.0, y + g.th + 6.0) {
                if let Some(c) = self.tiles.get_mut(&al) { c.used = self.frame; }
                continue;
            }
            // a chosen album: the rows' highlight, around the cover and its two lines
            if self.sel_albums.contains_key(&al) { self.rrect_in(x - 8.0, y - 8.0, x + g.tw + 8.0, y + g.tw + 48.0, 8.0, 0xffffff, SEL_A, v.top, v.bottom); }
            let (px_, py_) = ((x * s).round() as i32, (y * s).round() as i32);
            if self.ensure_tile(al, tile_px) {
                let img = &self.tiles[&al].img;
                if img.width() == tile_px { blit(self.px(), cw, ch, img, px_, py_, gy0, gy1); }
                else { blit_scaled(self.px(), cw, ch, img, px_, py_, tile_px as i32, gy0, gy1); }
            } else {
                // no artwork: the mockup's quiet square with a disc outline
                let (t, b) = (y.max(v.top), (y + g.tw).min(v.bottom));
                if b > t { self.rect(x, t, x + g.tw, b, 0x1f1f1f); }
                let (iy, isz) = (y + g.tw / 2.0 - 17.0, 34.0);
                if iy < v.bottom && iy + isz > v.top { self.page_icon(&self.ic.disc, x + g.tw / 2.0 - 17.0, iy, isz, T3); }
            }
            // the two lines under the cover slide under the bars like everything else (cut at the edge, never popping)
            if y + g.tw + 6.0 < v.bottom && y + g.tw + 43.0 > v.top {
                let ab = self.lib.album(al);
                let line2 = match sub {
                    Sub::ArtistYear => if ab.year.is_empty() { ab.artist.clone() } else { format!("{} · {}", ab.artist, ab.year) },
                    Sub::Year => ab.year.clone(),
                };
                // a search's words marked where they appear (behind the text)
                let (r1, r2) = ((x, y + g.tw + 6.0, x + g.tw, y + g.tw + 26.0), (x, y + g.tw + 25.0, x + g.tw, y + g.tw + 43.0));
                self.mark_text(&w16(&ab.title), F_BODY, r1, v.top, v.bottom);
                if !line2.is_empty() { self.mark_text(&w16(&line2), F_SMALL, r2, v.top, v.bottom); }
                self.text(Text { s: w16(&ab.title), font: F_BODY, r: r1, color: T1, right: false, spacing: false });
                if !line2.is_empty() { self.text(Text { s: w16(&line2), font: F_SMALL, r: r2, color: T2, right: false, spacing: false }); }
            }
        }
        if let Some((_, p)) = &g.panel { self.draw_panel(p, v); }
    }

    /// The album panel: the cover's own colour as its surface, the title with play/pause beside it, "artist (year)" in
    /// the cover's hue, the tracks in balanced columns with the playing one lit, and a round × at the top right.
    /// Everything is drawn through the rows a frame may touch (the strip in a glide frame), so it slides under the bars.
    pub(crate) unsafe fn draw_panel(&mut self, geo: &PanelGeo, v: View) {
        let s = self.s;
        let (px, py) = (geo.x, v.y(geo.top));
        if py >= v.bottom || py + geo.h <= v.top { return; }
        let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
        let (gy0, gy1) = self.clip_px(v.top, v.bottom);
        let album = geo.album;
        let (title, artist, year) = { let a = self.lib.album(album); (w16(&a.title), a.artist.clone(), a.year.clone()) };
        let title_w = self.text_w(&title, F_PANEL_TITLE).min(geo.w - 2.0 * P_PAD_X - 80.0);
        self.ensure_panel_bg(album, (geo.w * s).round() as u32, (geo.h * s).round() as u32);
        if self.panel_bg.is_none() { return; }
        // the panel's own surface is not "empty space" (a click there leaves it open)
        let (bt, bb) = (py.max(v.top), (py + geo.h).min(v.bottom));
        if bb > bt { self.hit((px, bt, geo.w, bb - bt), Click::Block); }
        let Some(bg) = &self.panel_bg else { return };
        let avg = bg.avg;
        let lit = T1; // the playing row's text (on a faint lift)
        let (l, t, r, b) = ((px * s).round(), (py * s).round(), ((px + geo.w) * s).round(), ((py + geo.h) * s).round());
        let (ct, cb) = (t.max(gy0 as f32), b.min(gy1 as f32));
        let (vy0, vy1) = ((v.top * s).round(), (v.bottom * s).round());
        let (mut pm, dy) = self.pm_rows();
        let at = |x: ts::Transform| x.post_translate(0.0, -dy);
        // pointer from the open cover into the panel, in the panel's own colour at that point: 11 DIPs tall above the
        // panel's edge, about 24 wide where it meets it (the panel covers the rest)
        let (ncx, base) = ((geo.tile_cx * s).round(), t + 1.0 * s);
        let (apex, half) = (t - 11.0 * s, 13.0 * s);
        if base > vy0 && apex < vy1 {
            let sx = ((ncx - l).max(0.0) as u32).min(bg.w - 1);
            let p = &bg.img.data()[(sx as usize) * 4..(sx as usize) * 4 + 3];
            let c = (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32;
            let mut pb = ts::PathBuilder::new();
            pb.move_to(ncx - half, base); pb.line_to(ncx, apex); pb.line_to(ncx + half, base); pb.close();
            if let Some(path) = pb.finish() { pm.fill_path(&path, &paint(c, true), ts::FillRule::Winding, at(ts::Transform::identity()), None); }
        }
        if cb > ct {
            let rad = (6.0 * s).round();
            let band = |pm: &mut ts::PixmapMut, y0: f32, y1: f32, top: bool| {
                if let Some(path) = rrect_path(l, y0, r, y1, rad, top, !top) {
                    let mut pnt = ts::Paint::default();
                    pnt.shader = ts::Pattern::new(bg.img.as_ref(), ts::SpreadMode::Pad, ts::FilterQuality::Nearest, 1.0, ts::Transform::from_scale(1.0, bg.h as f32 / bg.img.height() as f32).post_translate(l, t));
                    pnt.anti_alias = true;
                    pm.fill_path(&path, &pnt, ts::FillRule::Winding, ts::Transform::from_translate(0.0, -dy), None);
                }
            };
            // the rounded ends where they are in view (and in the strip), the straight middle copied row by row
            let mid0 = if t >= vy0 { if t < cb && t + rad > ct { band(&mut pm, t, t + rad, true); } t + rad } else { ct };
            let mid1 = if b <= vy1 { if b - rad < cb && b > ct { band(&mut pm, b - rad, b, false); } b - rad } else { cb };
            let (m0, m1) = (mid0.max(ct), mid1.min(cb));
            if m1 > m0 { blit_rows(self.px(), cw, ch, &bg.img, l as i32, t as i32, bg.h as i32, m0 as i32, m1 as i32); }
        }
        let sc = at(ts::Transform::from_scale(s, s));
        let meets = |a: f32, z: f32| z > v.top && a < v.bottom;
        // close (round, top right) and play/pause beside the title
        let (ccx, ccy) = (px + geo.w - 14.0 - 13.0, py + 12.0 + 13.0);
        if meets(ccy - 13.0, ccy + 13.0) {
            if let Some(c) = ts::PathBuilder::from_circle(ccx, ccy, 13.0) { pm.fill_path(&c, &painta(0xffffff, 36), ts::FillRule::Winding, sc, None); }
            self.page_icon(&self.ic.close, ccx - 5.0, ccy - 5.0, 10.0, T1);
            self.hit((ccx - 13.0, ccy - 13.0, 26.0, 26.0), Click::PanelClose);
        }
        let cur = self.cur();
        let here = self.cur_album() == album;
        // (centred on the title's capitals)
        let (bx, by) = (px + P_PAD_X + title_w + 12.0, py + P_PAD_TOP + 12.0 + self.cap_mid(F_PANEL_TITLE) - 9.0);
        if meets(by, by + 18.0) {
            self.page_icon(if here && self.playing { &self.ic.pause_fill } else { &self.ic.play_fill }, bx, by, 18.0, ICON_STRONG);
            self.hit((bx - 3.0, by - 3.0, 24.0, 24.0), Click::PanelPlay(album));
        }
        // rows: geometry (only those in view are touched), the lit row and its speaker / paused mark
        let mut rows: Vec<(Item, f32, f32, f32, f32, u64)> = Vec::new(); // (item, x, y, width, height, album position)
        let list0 = geo.top + self.fx(P_PAD_TOP + P_HEADER + P_LIST_GAP);
        let fxd = |d: f64| (d * self.s as f64 * FX as f64).round() as Fx;
        for c in 0..geo.cols {
            let start = c * geo.per;
            if start >= geo.n_items { break; }
            let end = (start + geo.per).min(geo.n_items);
            let x0 = px + P_PAD_X + c as f32 * (geo.col_w + COL_GAP);
            // one column may run wide (whole titles); several stay narrow so each time sits near its title
            let row_w = geo.col_w.min(if geo.cols == 1 { ROW_MAX } else { 440.0 });
            let ry = |g: u64| v.y(list0 + fxd(geo.y_off(start, g)));
            let (mut lo, mut hi) = (start, end);
            while lo < hi { let mid = lo + (hi - lo) / 2; if ry(mid) + ROW_H <= v.top { lo = mid + 1 } else { hi = mid } }
            let mut g = lo;
            while g < end {
                let y = ry(g);
                if y >= v.bottom { break; }
                let item = geo.item(g);
                let hh = if let Item::Disc(_) = item { DISC_H } else { ROW_H };
                if meets(y, y + hh) { rows.push((item, x0, y, row_w, hh, if let Item::Track(p) = item { p } else { 0 })); }
                g += 1;
            }
        }
        // the tracks on screen, fetched by album position
        // each run of consecutive positions (a column's visible rows) is one small indexed range
        let mut i = 0;
        while i < rows.len() {
            let Item::Track(p0) = rows[i].0 else { i += 1; continue };
            let mut j = i + 1;
            while j < rows.len() && matches!(rows[j].0, Item::Track(p) if p == p0 + (j - i) as u64) { j += 1; }
            let ids = self.lib.album_range(geo.album, p0, p0 + (j - i) as u64);
            for (k, r) in rows[i..j].iter_mut().enumerate() { r.0 = Item::Track(ids.get(k).copied().unwrap_or(0)); }
            i = j;
        }
        for &(item, x0, y, row_w, hh, idx) in &rows {
            let Item::Track(k) = item else { continue };
            self.hit((x0, y.max(v.top), row_w, hh), Click::Track(k, idx, 2));
            // one highlight everywhere: the chosen rows; the playing one is marked by its speaker, not a colour
            if self.selected.contains(&k) {
                if let Some(path) = rrect_path(x0 * s, y * s, (x0 + row_w) * s, (y + hh) * s, 3.0 * s, true, true) {
                    pm.fill_path(&path, &painta(0xffffff, SEL_A), ts::FillRule::Winding, at(ts::Transform::identity()), None);
                }
            }
            if k == cur {
                if self.playing { self.page_icon(&self.ic.speaker_fill, x0 + 10.0 + 30.0 - 14.0, y + 7.0, 14.0, lit); }
                else { self.page_icon(&self.ic.paused_small, x0 + 10.0 + 30.0 - 12.0, y + 8.0, 12.0, lit); }
            }
        }
        if meets(py + P_PAD_TOP, py + P_PAD_TOP + 24.0) {
            self.text(Text { s: title, font: F_PANEL_TITLE, r: (px + P_PAD_X, py + P_PAD_TOP, px + P_PAD_X + title_w + 2.0, py + P_PAD_TOP + 24.0), color: T1, right: false, spacing: false });
        }
        if meets(py + P_PAD_TOP + 26.0, py + P_PAD_TOP + 45.0) {
            // artist (year) · N tracks · total time
            let a = self.lib.album(album);
            let secs = self.lib.album_secs(album);
            let n = a.n_tracks;
            let size = format!("{} track{} · {}", thousands(n as usize), if n == 1 { "" } else { "s" }, fmt_long(secs as f32));
            let ay = if year.is_empty() { format!("{artist} · {size}") } else { format!("{artist} ({year}) · {size}") };
            self.text(Text { s: w16(&ay), font: F_PANEL_ARTIST, r: (px + P_PAD_X, py + P_PAD_TOP + 26.0, px + geo.w - 60.0, py + P_PAD_TOP + 45.0), color: hue_text(avg), right: false, spacing: false });
        }
        let dim = tint(avg, 0.55);
        for &(item, x0, y, row_w, hh, _) in &rows {
            if !self.fresh(y - 6.0, y + hh + 6.0) { continue; }
            match item {
                Item::Disc(d) => self.text(Text { s: w16(&format!("Disc {d}")), font: F_SMALL, r: (x0 + 10.0, y + 4.0, x0 + row_w, y + hh), color: dim, right: false, spacing: false }),
                Item::Track(k) => {
                    let tr = self.lib.track(k);
                    let on = k == cur;
                    let (c_num, c_title, c_art, c_dur) = if on { (lit, lit, lit, lit) } else { (dim, T1, dim, dim) };
                    if !on { self.text(Text { s: w16(&tr.no.to_string()), font: F_BODY, r: (x0 + 10.0, y, x0 + 40.0, y + hh), color: c_num, right: true, spacing: false }); }
                    let title_r = x0 + row_w - 10.0 - 44.0 - 8.0;
                    let tt = w16(&tr.title);
                    // a guest artist sits right after the title, smaller and dimmer
                    if tr.artist != artist && !tr.artist.is_empty() {
                        let ax = x0 + 48.0 + self.text_w(&tt, F_BODY) + 8.0;
                        if ax < title_r - 20.0 { self.text(Text { s: w16(&tr.artist), font: F_SMALL, r: (ax, y + 1.0, title_r, y + hh), color: c_art, right: false, spacing: false }); }
                    }
                    self.text(Text { s: tt, font: F_BODY, r: (x0 + 48.0, y, title_r, y + hh), color: c_title, right: false, spacing: false });
                    self.text(Text { s: w16(&fmt_time(tr.secs)), font: F_BODY, r: (x0 + row_w - 10.0 - 44.0, y, x0 + row_w - 10.0, y + hh), color: c_dur, right: true, spacing: false });
                }
            }
        }
    }
}
