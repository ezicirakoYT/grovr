//! The four pages (Albums, Artists, Folders, Tracks). Each reads only the rows it shows from the library, by rank.
//! Vertical positions are content coordinates in `Fx` (128-bit fixed point), exact at any list length; everything is
//! turned into small on-screen DIPs only for the rows actually in view.
use crate::*;
use grid::{Sub, View};
use library::List;

const ROW_LIST: f32 = 34.0; // the artist list
const ROW_TRK: f32 = 32.0; // the Tracks table
const HERO_H: f32 = 168.0;
const HERO_ART_W: f32 = 2400.0; // the header art's width (DIPs): built once per scale, wider than any page shows
const HERO_FADE: f32 = 0.78; // where it starts fading into the page (a share of its height) // the artist header band
const HERO_PIC: f32 = 112.0; // the artist's picture in it, and how far down
const HERO_PIC_Y: f32 = 26.0;
pub(crate) const TRK_HEAD: f32 = TOP + 8.0 + 34.0; // where the Tracks table's rows start (under its header)
pub(crate) const FOLD_HEAD: f32 = TOP + 40.0 + 34.0; // where the folder list's rows start (under its path and header)
/// Thumbnail cache key of an artist's own picture (album covers use the album id).
pub(crate) const PIC: u64 = 1 << 63;

impl App {
    /// A page with nothing to show: what the search was, what to try, and where else it did find something (while a
    /// broad search is still counting, only that it is).
    pub(crate) unsafe fn empty(&mut self, texts: &mut Vec<Text>, x: f32, y: f32, w: f32, what: &str) {
        if self.sq.is_empty() && self.lib.n_tracks == 0 { self.welcome(texts, x, y, w); return; }
        let q = String::from_utf16_lossy(&self.query).trim().to_string();
        let line = |s: String, font: usize, top: f32, h: f32, color: u32| { let s = w16(&s); let tw = self.text_w(&s, font).min(w); Text { s, font, r: (x, top, x + w, top + h), color, right: false, spacing: false }.centered(tw) };
        if self.sq.is_empty() { texts.push(line(format!("No {what} yet."), F_BODY, y + 40.0, 22.0, T2)); return; }
        if self.lib.building(None) { texts.push(line("Searching\u{2026}".into(), F_BODY, y + 40.0, 22.0, T3)); return; }
        let cx = x + w / 2.0;
        self.icon(&self.ic.search, cx - 18.0, y + 36.0, 36.0, 0x3a3a3a);
        texts.push(line(format!("No {what} for \u{201c}{q}\u{201d}"), F_PANEL_TITLE, y + 84.0, 28.0, T1));
        let tip = if q.contains(':') || q.contains('>') || q.contains('<') { "Check the spelling, or try removing a filter." } else { "Check the spelling, or try fewer words." };
        texts.push(line(tip.into(), F_BODY, y + 114.0, 22.0, T3));
        // the other tabs' matches
        let mut other: Vec<String> = Vec::new();
        for (l, one, many) in [(List::Albums, "album", "albums"), (List::Artists, "artist", "artists"), (List::Tracks, "track", "tracks")] {
            if many == what { continue; }
            let n = self.lib.count(l);
            if n > 0 { other.push(format!("{} {}", thousands(n), if n == 1 { one } else { many })); }
        }
        if !other.is_empty() {
            let last = other.pop().unwrap();
            let list = if other.is_empty() { last } else { format!("{} and {last}", other.join(", ")) };
            texts.push(line(format!("Found {list} on the other tabs."), F_BODY, y + 140.0, 22.0, T2));
        }
    }
    /// A library with nothing in it yet (the first launch on a PC): where the music comes from — a folder to choose,
    /// the Windows Music folder in one click, or a folder dropped on the window; while the first scan runs, how far
    /// it has come.
    unsafe fn welcome(&mut self, texts: &mut Vec<Text>, x: f32, y: f32, w: f32) {
        let cx = x + w / 2.0;
        let line = |me: &Self, s: &str, font: usize, top: f32, h: f32, color: u32| { let s = w16(s); let tw = me.text_w(&s, font).min(w); Text { s, font, r: (x, top, x + w, top + h), color, right: false, spacing: false }.centered(tw) };
        self.icon(&self.ic.note, cx - 22.0, y + 44.0, 44.0, 0x4a4a4a);
        if let Some(st) = self.scan_status() {
            texts.push(line(self, "Adding your music\u{2026}", F_PANEL_TITLE, y + 104.0, 28.0, T1));
            texts.push(line(self, &st, F_BODY, y + 136.0, 22.0, T2));
            return;
        }
        texts.push(line(self, "Add your music", F_PANEL_TITLE, y + 104.0, 28.0, T1));
        texts.push(line(self, "Choose the folder your music is in. Grovr finds every song inside it, in any format.", F_BODY, y + 136.0, 22.0, T2));
        let music = crate::music_folder();
        let (l1, l2) = ("Choose folder\u{2026}", "Use my Music folder");
        let bw1 = self.text_w(&w16(l1), F_BODY) + 24.0;
        let bw2 = if music.is_some() { self.text_w(&w16(l2), F_BODY) + 24.0 + 12.0 } else { 0.0 };
        let bx = cx - (bw1 + bw2) / 2.0;
        let x2 = self.button(texts, bx, y + 176.0, l1, Some(Click::AddFolder));
        if music.is_some() { self.button(texts, x2 + 12.0, y + 176.0, l2, Some(Click::UseMusic)); }
        texts.push(line(self, "You can also drop a folder onto this window.", F_SMALL, y + 222.0, 20.0, T3));
    }
    /// Genres: the list on the left (the Artists tab's surface), the chosen genre's albums beside it under its name.
    pub(crate) unsafe fn page_genres(&mut self, texts: &mut Vec<Text>) {
        let (cw, bottom, s) = (self.content_w(), self.h - BAR, self.s);
        let n = self.lib.count(List::Genres);
        if n == 0 {
            let why = if self.lib.v10 { "No genres: none of your files has a genre tag yet." } else { "Genres appear after the next library scan." };
            let t = w16(why);
            let tw = self.text_w(&t, F_BODY);
            texts.push(Text { s: t, font: F_BODY, r: (PAD, TOP + GRID_TOP + 40.0, cw - PAD, TOP + GRID_TOP + 62.0), color: T2, right: false, spacing: false }.centered(tw));
            return;
        }
        let sel = self.gen_sel.filter(|&g| g < n).unwrap_or(0);
        self.rect(0.0, TOP, LIST_W, bottom, 0x111111);
        let (y0, step) = (self.fx(10.0), self.fx(ROW_LIST));
        if std::mem::take(&mut self.list_reveal) {
            let row = y0 + sel as Fx * step;
            let view = self.fx(bottom - TOP);
            let p = self.pos[Region::List as usize];
            if row < p || row + step > p + view { self.jump(Region::List, (row - 3 * step).max(0)); }
        }
        self.scroller(Region::List, 0.0, TOP, LIST_W, bottom - TOP, y0 + n as Fx * step + self.fx(40.0));
        let v = self.view(Region::List, TOP, bottom);
        let (first, last) = self.rows_visible(&v, y0, step, n);
        let rows = self.lib.ids(List::Genres, first, last);
        // the chosen genre's page, laid out first: everything this frame shows is decoded together
        let (x0, dw) = (LIST_W, cw - LIST_W);
        let (ix, iw) = (x0 + PAD, dw - 2.0 * PAD);
        let body_y = self.fx(HEAD_G);
        let g = self.grid(List::GenreAlbums(sel), ix, body_y, iw.max(150.0), 150.0, 20.0, 22.0, self.art_alb);
        if self.tab == GENRES { self.hold_tile(&g, List::GenreAlbums(sel), Region::Detail, TOP); }
        self.show_open_panel(&g, Region::Detail, TOP, bottom, 12.0);
        self.scroller(Region::Detail, x0, TOP, dw, bottom - TOP, g.bottom + self.fx(40.0));
        let pv = self.view(Region::Detail, TOP, bottom);
        {
            let cpx = (22.0 * s).round() as u32;
            let keys: Vec<(u64, u32)> = rows.iter().filter_map(|&gid| self.lib.genre(gid).cover.map(|c| (c, cpx))).collect();
            let shown = self.grid_shown(&g, pv);
            let mut wants = self.want_tiles(&shown, (g.tw * s).round() as u32);
            wants.extend(self.want_thumbs(&keys));
            self.fetch(wants);
        }
        for (k, gid) in rows.into_iter().enumerate() {
            let y = v.y(y0 + (first + k as u64) as Fx * step);
            if y + ROW_LIST <= TOP || y >= bottom { continue; }
            let on = gid == sel;
            if on {
                self.rect(9.0, y.max(TOP), LIST_W, (y + ROW_LIST).min(bottom), PAGE);
                if v.inside(y, y + ROW_LIST) { self.rrect(4.0, y, 16.0, y + ROW_LIST, 5.0, PAGE, 255); }
            }
            self.hit((4.0, y.max(TOP), LIST_W - 4.0, ROW_LIST), Click::GenreRow(gid));
            if !v.inside(y, y + ROW_LIST) { continue; }
            let gr = self.lib.genre(gid);
            match gr.cover { Some(c) => self.small_cover(c, 14.0, y + 6.0, 22.0), None => { self.rrect(14.0, y + 6.0, 36.0, y + 28.0, 4.0, 0x262626, 255); } }
            let count = w16(&thousands(gr.n_albums));
            let cw_ = self.text_w(&count, F_SMALL);
            texts.push(Text { s: count, font: F_SMALL, r: (LIST_W - 18.0 - cw_ - 4.0, y, LIST_W - 18.0, y + ROW_LIST), color: if on { T2 } else { T3 }, right: true, spacing: false });
            texts.push(Text { s: w16(&gr.name), font: F_BODY, r: (46.0, y, LIST_W - 18.0 - cw_ - 10.0, y + ROW_LIST), color: T1, right: false, spacing: false });
        }
        self.flush(texts);
        // the genre's name with play beside it, then what it holds; its albums below
        let gr = self.lib.genre(sel);
        let hy = pv.y(0) + 18.0;
        if pv.inside(hy, hy + 34.0) {
            let name = w16(&gr.name);
            let nw = self.text_w(&name, F_ARTIST).min(iw - 40.0);
            texts.push(Text { s: name, font: F_ARTIST, r: (ix, hy, ix + nw + 2.0, hy + 34.0), color: T1, right: false, spacing: false });
            // play (pause while one of the genre's tracks plays), centred on the name's capitals
            let iy = hy + 17.0 + self.cap_mid(F_ARTIST) - 9.0;
            self.page_icon(if self.playing && self.genre_here(sel) { &self.ic.pause_fill } else { &self.ic.play_fill }, ix + nw + 12.0, iy, 18.0, ICON_STRONG);
            self.hit((ix + nw + 9.0, iy - 3.0, 24.0, 24.0), Click::GenrePlay(sel));
        }
        if pv.inside(hy + 36.0, hy + 56.0) {
            texts.push(Text { s: w16(&format!("{} album{} \u{00b7} {} track{}", thousands(gr.n_albums), if gr.n_albums == 1 { "" } else { "s" }, thousands(gr.n_tracks), if gr.n_tracks == 1 { "" } else { "s" })), font: F_BODY, r: (ix, hy + 36.0, ix + iw, hy + 56.0), color: T2, right: false, spacing: false });
        }
        self.draw_grid(&g, pv, Sub::ArtistYear, texts);
    }
    pub(crate) fn view(&self, region: Region, top: f32, bottom: f32) -> View { View { top, bottom, pos: self.pos[region as usize], s: self.s } }
    /// First and last (exclusive) row of a uniform list in view: rows `step` apart starting at content position y0.
    pub(crate) fn rows_visible(&self, v: &View, y0: Fx, step: Fx, n: u64) -> (u64, u64) {
        let (a, b) = v.span(0.0);
        let first = ((a - y0).div_euclid(step)).clamp(0, n as Fx) as u64;
        let last = ((b - y0).div_euclid(step) + 1).clamp(0, n as Fx) as u64;
        (first, last)
    }

    // ---------- Albums: one full-page grid

    /// A panel just opened by a click: scroll down only as far as it takes to show all of it (never past its row).
    fn show_open_panel(&mut self, g: &grid::Grid, r: Region, view_top: f32, view_bottom: f32, row_gap: f32) {
        if !std::mem::take(&mut self.show_panel) { return; }
        let Some((row, p)) = &g.panel else { return };
        let i = r as usize;
        let row_top = g.row_y(*row) - self.fx(row_gap);
        let p_bottom = p.top + self.fx(p.h + 16.0);
        let want = (p_bottom - self.fx(view_bottom - view_top)).min(row_top).max(self.pos[i]);
        if want != self.pos[i] { self.jump(r, want); }
    }

    /// After a cover was clicked: the scroll that puts it on the same screen row it was on (a panel closing above it
    /// would otherwise pull it up), to the device pixel. At the very top or end of the page the scroll can only go so
    /// far: there it stops, and the cover moves by what's left (no blank room is added).
    fn hold_tile(&mut self, g: &grid::Grid, list: List, r: Region, top: f32) {
        let Some((al, y)) = self.tile_hold.take() else { return };
        let Some(rank) = self.lib.rank(list, al) else { return };
        let content = g.row_y(rank / g.cols);
        let (top_px, want) = ((top * self.s).round() as Fx, (y * self.s).round() as Fx);
        let land = |pos: Fx| top_px + (content - pos + FX / 2).div_euclid(FX); // as View::y places it
        let k = (content - (want - top_px) * FX).div_euclid(FX);
        let pos = [k * FX, (k + 1) * FX, (k - 1) * FX].into_iter().find(|&p| land(p) == want).unwrap_or(k * FX);
        self.jump(r, pos);
        if std::env::var("RT_PERF").is_ok() { eprintln!("hold album {al}: was on px row {want}, placed on {} (pos {})", land(pos.max(0)), pos.max(0)); }
    }

    pub(crate) unsafe fn page_albums(&mut self, texts: &mut Vec<Text>) {
        let (cw, bottom) = (self.content_w(), self.h - BAR);
        let g = self.grid(List::Albums, PAD, self.fx(GRID_TOP), cw - 2.0 * PAD, TILE_MIN, GAP_X, GAP_Y, self.open);
        if self.tab == 0 { self.hold_tile(&g, List::Albums, Region::Main, TOP); }
        if self.reveal {
            if let Some(r) = self.open.and_then(|o| self.lib.rank(List::Albums, o)) { self.jump(Region::Main, g.row_y(r / g.cols) - self.fx(GRID_TOP)); }
            self.reveal = false;
        }
        if let Some(r) = self.goto_row.take() { self.jump(Region::Main, g.row_y(r.min(g.n.saturating_sub(1)) / g.cols) - self.fx(GRID_TOP)); }
        self.show_open_panel(&g, Region::Main, TOP, bottom, GRID_TOP);
        let p0 = self.pos[Region::Main as usize];
        self.scroller(Region::Main, 0.0, TOP, cw, bottom - TOP, g.bottom + self.fx(40.0));
        if p0 != self.pos[Region::Main as usize] && std::env::var("RT_PERF").is_ok() { eprintln!("scroll clamped {p0} -> {}", self.pos[Region::Main as usize]); }
        let v = self.view(Region::Main, TOP, bottom);
        self.draw_grid(&g, v, Sub::ArtistYear, texts);
        // testing: RT_HITDUMP prints where each visible cover is (album, x, y in DIPs)
        if std::env::var("RT_HITDUMP").is_ok() { let t: Vec<String> = self.page_hits.iter().chain(self.hits.iter()).filter_map(|(r, c)| match c { Click::Tile(a, _) => Some(format!("{a}@{:.0},{:.0}", r.0, r.1)), _ => None }).collect(); eprintln!("tiles {}", t.join(" ")); }
        if g.n == 0 { self.empty(texts, PAD, TOP + GRID_TOP, cw - 2.0 * PAD, "albums"); }
    }

    // ---------- tables: columns that line up; the column names as small spaced caps (the tabs' voice), nothing else

    /// Columns across [x0, x1], 18 apart: each is (width — a share of what's left when `flex`, else DIPs; right-aligned).
    pub(crate) fn columns(x0: f32, x1: f32, spec: &[(f32, bool, bool)]) -> Vec<(f32, f32, bool)> {
        let fixed: f32 = spec.iter().filter(|c| !c.1).map(|c| c.0).sum();
        let share: f32 = spec.iter().filter(|c| c.1).map(|c| c.0).sum();
        let flex = ((x1 - x0) - fixed - 18.0 * (spec.len() as f32 - 1.0)).max(10.0);
        let mut x = x0;
        spec.iter().map(|&(w, is_flex, right)| { let w = if is_flex { flex * w / share } else { w }; let c = (x, w, right); x += w + 18.0; c }).collect()
    }
    /// The header row: the column names.
    pub(crate) unsafe fn table_header(&mut self, cols: &[(f32, f32, bool)], labels: &[&str], _x0: f32, _x1: f32, y: f32, texts: &mut Vec<Text>) {
        for (&(x, w, right), l) in cols.iter().zip(labels) {
            texts.push(Text { s: w16(&l.to_uppercase()), font: F_CAPS, r: (x, y, x + w + 4.0, y + 30.0), color: T3, right, spacing: true });
        }
    }
    /// One row: the playing one on the selection tone; cells in their columns. The row is cut by the list's edges (it
    /// slides under the header), never reshaped there.
    pub(crate) unsafe fn table_row(&mut self, cols: &[(f32, f32, bool)], x0: f32, x1: f32, y: f32, top: f32, bottom: f32, sel: bool, on: bool, cells: Vec<(Vec<u16>, u32)>, texts: &mut Vec<Text>) {
        if y + ROW_TRK > top && y < bottom {
            if sel { self.rrect_in(x0 - 30.0, y, x1 + 12.0, y + ROW_TRK, 5.0, 0xffffff, SEL_A, top, bottom); }
            if on { self.page_icon_in(&self.ic.speaker_fill, x0 - 25.0, y + (ROW_TRK - 14.0) / 2.0, 14.0, T1, top, bottom); }
        }
        if !self.fresh(y - 6.0, y + ROW_TRK + 6.0) { return; }
        for (k, (&(x, w, right), (s, c))) in cols.iter().zip(cells).enumerate() {
            // on the Tracks page, a search's words marked in the title, artist and album
            if self.tab == 3 && k < 3 && !right { self.mark_text(&s, F_BODY, (x, y, x + w, y + ROW_TRK), top, bottom); }
            texts.push(Text { s, font: F_BODY, r: (x, y, x + w, y + ROW_TRK), color: c, right, spacing: false });
        }
    }

    // ---------- Folders: the library's real folder tree as an Explorer list — this folder's folders, then its files

    pub(crate) unsafe fn page_folders(&mut self, texts: &mut Vec<Text>) {
        let (cw, bottom) = (self.content_w(), self.h - BAR);
        let f = self.folder;
        let fr = self.lib.folder(f);
        let (nf, nt) = (self.lib.count(List::Folders(f)), self.lib.count(List::FolderFiles(f)));
        let n = nf + nt;
        let rows_top = FOLD_HEAD;
        let step = self.fx(ROW_TRK);
        if let Some(r) = self.goto_row.take() { self.jump(Region::Main, r.min(n.saturating_sub(1)) as Fx * step); }
        self.scroller(Region::Main, 0.0, rows_top, cw, bottom - rows_top, n as Fx * step + self.fx(40.0));
        let v = self.view(Region::Main, rows_top, bottom);
        let (x0, x1) = (TABLE_L, cw - TABLE_R);
        // Name (with a small mark: a folder, or a note for a track) · what's inside / the artist · time · format
        // a folder of only folders: what's inside sits right beside the names; otherwise the files' columns
        let spec: &[(f32, bool, bool)] = if nt == 0 { &[(460.0, false, false), (1.0, true, false), (0.0, false, true), (0.0, false, false)] } else { &[(2.4, true, false), (1.4, true, false), (48.0, false, true), (64.0, false, false)] };
        let base = Self::columns(x0, x1, spec);
        let mark_x = base[0].0;
        let cols = [(base[0].0 + 26.0, base[0].1 - 26.0, false), base[1], base[2], base[3]]; // names sit after their mark
        let (first, last) = self.rows_visible(&v, 0, step, n);
        let cur = self.cur();
        let mut marks: Vec<(bool, f32, f32)> = Vec::new();
        if first < nf {
            for (k, id) in self.lib.ids(List::Folders(f), first, last.min(nf)).into_iter().enumerate() {
                let i = first + k as u64;
                let y = v.y(i as Fx * step);
                self.hit((x0 - 30.0, y.max(rows_top), x1 - x0 + 42.0, ROW_TRK), Click::Folder(id));
                let sub = self.lib.folder(id);
                let what = match (sub.n_folders, sub.n_all) {
                    (0, n) => format!("{} track{}", thousands(n), if n == 1 { "" } else { "s" }),
                    (k, n) => format!("{} folder{} · {} tracks", thousands(k), if k == 1 { "" } else { "s" }, thousands(n)),
                };
                let cells = vec![(w16(&sub.name), T1), (w16(&what), T3), (Vec::new(), T2), (Vec::new(), T2)];
                self.table_row(&cols, x0, x1, y, rows_top, bottom, false, false, cells, texts);
                marks.push((true, mark_x, y));
            }
        }
        if last > nf {
            let a = first.max(nf) - nf;
            for (k, (t, name)) in self.lib.folder_files(f, a, last - nf).into_iter().enumerate() {
                let i = nf + a + k as u64;
                let y = v.y(i as Fx * step);
                self.hit((x0 - 30.0, y.max(rows_top), x1 - x0 + 42.0, ROW_TRK), Click::Track(t, a + k as u64, 1));
                let tr = self.lib.track(t);
                // the file's own name, without its extension (the format has its own column)
                let stem = name.rsplit_once('.').map(|(s, _)| s.to_string()).unwrap_or(name);
                let cells = vec![(w16(&stem), T1), (w16(&tr.artist), T2), (w16(&fmt_time(tr.secs)), T2), (w16(&tr.format), T2)];
                let sel = self.selected.contains(&t);
                self.table_row(&cols, x0, x1, y, rows_top, bottom, sel, t == cur, cells, texts);
                marks.push((false, mark_x, y));
            }
        }
        // the marks are cut at the header's edge like the rows they sit in
        for (folder, x, y) in marks {
            if y + ROW_TRK > rows_top && y < bottom { self.page_icon_in(if folder { &self.ic.folder } else { &self.ic.note }, x, y + 7.0, 18.0, T3, rows_top, bottom); }
        }
        if n == 0 { texts.push(Text { s: w16("This folder is empty."), font: F_BODY, r: (x0, rows_top + 6.0, x1, rows_top + 28.0), color: T2, right: false, spacing: false }); }
        // the rows slide under the path and header; those are drawn over them
        self.text_clip = Some((rows_top, bottom));
        self.flush(texts);
        // the path: each folder above a link, this folder last and brighter
        let mut path = Vec::new();
        let mut p = fr.parent;
        while let Some(id) = p { path.push(id); p = self.lib.folder(id).parent; if path.len() > 64 { break; } }
        path.reverse();
        let cy = TOP + 10.0;
        let mut x = PAD;
        for id in path {
            let name = w16(&self.lib.folder(id).name);
            let w = self.text_w(&name, F_BODY);
            texts.push(Text { s: name, font: F_BODY, r: (x, cy, x + w + 2.0, cy + 24.0), color: T2, right: false, spacing: false });
            self.hit((x - 4.0, cy, w + 8.0, 24.0), Click::Folder(id));
            x += w + 9.0;
            texts.push(Text { s: w16("›"), font: F_BODY, r: (x, cy, x + 10.0, cy + 24.0), color: T3, right: false, spacing: false });
            x += 17.0;
        }
        texts.push(Text { s: w16(&fr.name), font: F_BAR_TITLE, r: (x, cy, x1, cy + 24.0), color: T1, right: false, spacing: false });
        let labels: &[&str] = if nt == 0 { &["Name", "Contents"] } else { &["Name", "Artist", "Time", "Format"] };
        self.table_header(&cols, labels, x0, x1, TOP + 40.0, texts);
    }

    // ---------- Tracks: the whole library as one table (title, artist, album, time, format)

    pub(crate) unsafe fn page_tracks(&mut self, texts: &mut Vec<Text>) {
        let (cw, bottom) = (self.content_w(), self.h - BAR);
        let head = TOP + 8.0;
        let rows_top = TRK_HEAD;
        let n = self.lib.count(List::Tracks);
        let step = self.fx(ROW_TRK);
        if let Some(r) = self.goto_row.take() { self.jump(Region::Main, r.min(n.saturating_sub(1)) as Fx * step); }
        self.scroller(Region::Main, 0.0, rows_top, cw, bottom - rows_top, n as Fx * step + self.fx(40.0));
        let v = self.view(Region::Main, rows_top, bottom);
        let (x0, x1) = (TABLE_L, cw - TABLE_R);
        let cols = Self::columns(x0, x1, &[(2.0, true, false), (1.2, true, false), (1.5, true, false), (48.0, false, true), (64.0, false, false)]);
        let (first, last) = self.rows_visible(&v, 0, step, n);
        let cur = self.cur();
        for (k, t) in self.lib.ids(List::Tracks, first, last).into_iter().enumerate() {
            let i = first + k as u64;
            let y = v.y(i as Fx * step);
            self.hit((x0 - 30.0, y.max(rows_top), x1 - x0 + 42.0, ROW_TRK), Click::Track(t, i, 0));
            let tr = self.lib.track(t);
            let album = self.lib.album(tr.album).title.clone();
            let cells = vec![(w16(&tr.title), T1), (w16(&tr.artist), T2), (w16(&album), T2), (w16(&fmt_time(tr.secs)), T2), (w16(&tr.format), T2)];
            let sel = self.selected.contains(&t);
            self.table_row(&cols, x0, x1, y, rows_top, bottom, sel, t == cur, cells, texts);
        }
        if n == 0 { self.empty(texts, x0, rows_top + 4.0, x1 - x0, "tracks"); }
        // the rows slide under the header (their text cut at its edge); the header is drawn over them
        self.text_clip = Some((rows_top, bottom));
        self.flush(texts);
        self.table_header(&cols, &["Title", "Artist", "Album", "Time", "Format"], x0, x1, head + 2.0, texts);
    }

    // ---------- Artists: a list on its own darker surface, the selected artist's page beside it

    pub(crate) unsafe fn page_artists(&mut self, texts: &mut Vec<Text>) {
        let (cw, bottom) = (self.content_w(), self.h - BAR);
        let n = self.lib.count(List::Artists);
        // the selected artist: chosen, else the one playing, else the first
        let sel = self.art_sel.filter(|&a| self.lib.rank(List::Artists, a).is_some())
            .or_else(|| self.lib.artist_of_album(self.cur_album()).filter(|&a| self.lib.rank(List::Artists, a).is_some()))
            .or_else(|| self.lib.ids(List::Artists, 0, 1).first().copied());
        // the list
        self.rect(0.0, TOP, LIST_W, bottom, 0x111111);
        let (y0, step) = (self.fx(10.0), self.fx(ROW_LIST));
        if self.list_reveal {
            if let Some(r) = sel.and_then(|a| self.lib.rank(List::Artists, a)) { self.jump(Region::List, (r as Fx - 3).max(0) * step); }
            self.list_reveal = false;
        }
        if let Some(r) = self.goto_row.take() { self.jump(Region::List, r.min(n.saturating_sub(1)) as Fx * step); }
        self.scroller(Region::List, 0.0, TOP, LIST_W, bottom - TOP, y0 + n as Fx * step + self.fx(40.0));
        let v = self.view(Region::List, TOP, bottom);
        let (first, last) = self.rows_visible(&v, y0, step, n);
        let cpx = (22.0 * self.s).round() as u32;
        let rows = self.lib.ids(List::Artists, first, last);
        // the artist's page is laid out first (nothing drawn yet), so everything this frame shows that isn't decoded
        // yet — the list's pictures, the page's own, its band, its covers — is decoded together, in one go
        let page = sel.map(|a| self.artist_geo(a, cw, bottom));
        {
            let mut keys: Vec<(u64, u32)> = Vec::new();
            for (k, &a) in rows.iter().enumerate() {
                let y = v.y(y0 + (first + k as u64) as Fx * step);
                if y + ROW_LIST <= TOP || y >= bottom || !v.inside(y, y + ROW_LIST) { continue; }
                let key = if self.lib.artist(a).pic { Some(PIC | a) } else { self.lib.artist_first_cover(a) };
                if let Some(key) = key { keys.push((key, cpx)); }
            }
            let mut wants = Vec::new();
            if let (Some(a), Some(g)) = (sel, &page) {
                let s = self.s;
                let pv = self.view(Region::Detail, TOP, bottom);
                let hy = pv.y(0);
                if hy + HERO_PIC_Y >= TOP - HERO_PIC {
                    let key = if self.lib.artist(a).pic { Some(PIC | a) } else { self.lib.artist_first_cover(a) };
                    if let Some(key) = key { keys.push((key, (HERO_PIC * s).round() as u32)); }
                }
                let shown = self.grid_shown(g, pv);
                wants.extend(self.want_tiles(&shown, (g.tw * s).round() as u32));
            }
            wants.extend(self.want_thumbs(&keys));
            self.fetch(wants);
        }
        for (k, a) in rows.into_iter().enumerate() {
            let y = v.y(y0 + (first + k as u64) as Fx * step);
            if y + ROW_LIST <= TOP || y >= bottom { continue; }
            let on = Some(a) == sel;
            if on {
                // the selected row is the page's own surface, running into the page (rounded on the left only)
                self.rect(9.0, y.max(TOP), LIST_W, (y + ROW_LIST).min(bottom), PAGE);
                if v.inside(y, y + ROW_LIST) { self.rrect(4.0, y, 16.0, y + ROW_LIST, 5.0, PAGE, 255); }
            }
            self.hit((4.0, y.max(TOP), LIST_W - 4.0, ROW_LIST), Click::ArtistRow(a));
            if !v.inside(y, y + ROW_LIST) { continue; }
            let ar = self.lib.artist(a);
            let _ = cpx;
            self.artist_under(25.0, y + 17.0, 11.0, false);
            self.artist_avatar(a, ar.pic, 14.0, y + 6.0, 22.0, if on { 1.0 } else { 0.72 });
            self.artist_over(&ar, 25.0, y + 17.0, 11.0, false, on);
            let count = w16(&thousands(ar.n_albums));
            let cw_ = self.text_w(&count, F_SMALL);
            texts.push(Text { s: count, font: F_SMALL, r: (LIST_W - 18.0 - cw_ - 4.0, y, LIST_W - 18.0, y + ROW_LIST), color: if on { T2 } else { T3 }, right: true, spacing: false });
            let nr = (46.0, y, LIST_W - 18.0 - cw_ - 10.0, y + ROW_LIST);
            self.mark_text(&w16(&ar.name), F_BODY, nr, TOP, bottom);
            texts.push(Text { s: w16(&ar.name), font: F_BODY, r: nr, color: T1, right: false, spacing: false });
        }
        let (Some(sel), Some(g)) = (sel, page) else { self.empty(texts, LIST_W + PAD, TOP + GRID_TOP, cw - LIST_W - 2.0 * PAD, "artists"); return };
        self.artist_page(sel, g, cw, bottom, texts);
    }

    /// The artist page's layout: its album grid, and its scrolling area (clamped, a just-opened panel brought into view).
    unsafe fn artist_geo(&mut self, sel: u64, cw: f32, bottom: f32) -> grid::Grid {
        let (x0, dw) = (LIST_W, cw - LIST_W);
        let (ix, iw) = (x0 + PAD, dw - 2.0 * PAD);
        let body_y = self.fx(HERO_H + 18.0);
        // the albums take the page's whole width (no tracks column beside them)
        let g = self.grid(List::ArtistAlbums(sel), ix, body_y, iw.max(150.0), 150.0, 20.0, 22.0, self.art_alb);
        if self.tab == 1 { self.hold_tile(&g, List::ArtistAlbums(sel), Region::Detail, TOP); }
        self.show_open_panel(&g, Region::Detail, TOP, bottom, 12.0);
        self.scroller(Region::Detail, x0, TOP, dw, bottom - TOP, g.bottom + self.fx(40.0));
        g
    }

    unsafe fn artist_page(&mut self, sel: u64, g: grid::Grid, cw: f32, bottom: f32, texts: &mut Vec<Text>) {
        let s = self.s;
        let x0 = LIST_W;
        let dw = cw - LIST_W;
        let (ix, iw) = (x0 + PAD, dw - 2.0 * PAD);
        let ar = self.lib.artist(sel);
        let v = self.view(Region::Detail, TOP, bottom);
        // the text block beside the picture: where it ends (the art quiets down behind it)
        let pic = HERO_PIC;
        let tx = ix + pic + 34.0 + if self.artist_style == 1 { 28.0 } else { 0.0 };
        let tw = (iw - pic - 34.0).min(760.0);
        let name = w16(&ar.name);
        let nw = self.text_w(&name, F_HERO).min(tw);
        let stats: Vec<String> = [format!("{} song{}", thousands(ar.n_tracks), if ar.n_tracks == 1 { "" } else { "s" }), fmt_long(ar.secs as f32), ar.years.clone()]
            .into_iter().filter(|x| !x.is_empty()).collect();
        let stats = w16(&stats.join(" · "));
        let bio = w16(&ar.bio);
        let text_end = tx + [nw, self.text_w(&stats, F_BODY), if ar.bio.is_empty() { 0.0 } else { self.text_w(&bio, F_BIO).min(tw) }, 220.0].into_iter().fold(0.0, f32::max);
        // header art: built once per scale, wider than the page and the same for every artist; its right end sits at
        // the page's right edge, and only the part in view is copied (rows above the fade are copied whole)
        let hy = v.y(0);
        let has_bio = !ar.bio.is_empty();
        let block = 40.0 + 2.0 + 20.0 + if has_bio { 8.0 + 39.0 } else { 0.0 } + 14.0 + 28.0;
        let by = hy + (HERO_H - block) / 2.0;
        if hy + HERO_H > TOP {
            let bw = (dw * s).round() as u32;
            self.ensure_hero(bw.max((HERO_ART_W * s).round() as u32), (HERO_H * s).round() as u32);
            if let Some(h) = &self.hero {
                let (cw_, ch_) = (self.canvas.w as i32, self.canvas.h as i32);
                let (bx, by) = ((x0 * s).round() as i32, (hy * s).round() as i32);
                let bw = (bw as i32).min(cw_ - bx);
                let off = h.w as i32 - bw;
                let (r0, r1) = self.clip_px(TOP, bottom);
                let opaque = (h.h as f32 * HERO_FADE) as i32;
                let dst = std::slice::from_raw_parts_mut(self.canvas.bits, (cw_ * ch_ * 4) as usize);
                let src = h.img.data();
                // the art dimmed behind the text (a share of 256 per column), back to full strength past it
                let scrim: Vec<u32> = {
                    let (lo, ramp) = (0.5, 200.0);
                    let (e, n) = ((text_end - x0) * s, ((text_end - x0 + ramp) * s).ceil() as usize);
                    (0..n.min(bw as usize)).map(|c| { let t = ((c as f32 - e) / (ramp * s)).clamp(0.0, 1.0); ((lo + (1.0 - lo) * t * t * (3.0 - 2.0 * t)) * 256.0) as u32 }).collect()
                };
                for row in by.max(r0).max(0)..(by + h.h as i32).min(r1).min(ch_) {
                    let sy = row - by;
                    let si = ((sy * h.w as i32 + off) * 4) as usize;
                    let di = ((row * cw_ + bx) * 4) as usize;
                    let (sr, dr) = (&src[si..si + bw as usize * 4], &mut dst[di..di + bw as usize * 4]);
                    if sy < opaque {
                        dr.copy_from_slice(sr);
                        for (d, &f) in dr.chunks_exact_mut(4).zip(&scrim) { for k in 0..3 { d[k] = ((d[k] as u32 * f) >> 8) as u8; } }
                        continue;
                    }
                    for (c, (d, s_)) in dr.chunks_exact_mut(4).zip(sr.chunks_exact(4)).enumerate() {
                        let f = scrim.get(c).copied().unwrap_or(256);
                        let ia = 255 - s_[3] as u32;
                        for k in 0..3 { d[k] = ((s_[k] as u32 * f >> 8) + (d[k] as u32 * ia + 127) / 255).min(255) as u8; }
                    }
                }
            }
        }
        // picture (round when it's a real photo of the artist, else their biggest album's cover)
        let py = hy + HERO_PIC_Y;
        if py >= TOP - pic {
            self.artist_under(ix + pic / 2.0, py + pic / 2.0, pic / 2.0, true);
            self.artist_avatar(sel, ar.pic, ix, py, pic, 1.0);
            self.artist_over(&ar, ix + pic / 2.0, py + pic / 2.0, pic / 2.0, true, true);
        }
        // the name large, the stats, two lines of bio, then Play all and Shuffle: one block beside the picture
        if v.inside(by, by + 40.0) { texts.push(Text { s: name, font: F_HERO, r: (tx - 1.0, by, tx + nw + 2.0, by + 40.0), color: T1, right: false, spacing: false }); }
        // what the grid below doesn't already say: how many songs, how long, which years
        let sy = by + 42.0;
        if v.inside(sy, sy + 20.0) { texts.push(Text { s: stats, font: F_BODY, r: (tx, sy, tx + tw, sy + 20.0), color: 0xb8b8b8, right: false, spacing: false }); }
        let mut ny = sy + 20.0;
        if has_bio {
            if v.inside(ny + 8.0, ny + 47.0) { texts.push(Text { s: bio, font: F_BIO, r: (tx, ny + 8.0, tx + tw, ny + 47.0), color: 0xcccccc, right: false, spacing: false }); }
            ny += 47.0;
        }
        let bt = ny + 14.0;
        if v.inside(bt - 4.0, bt + 32.0) {
            self.flush(texts); // the buttons' faces go under their labels
            let x = self.gloss_button(texts, tx, bt, "Play all", true, Click::ArtistPlay(sel));
            self.gloss_button(texts, x + 10.0, bt, "Shuffle", false, Click::ArtistShuffle(sel));
        }
        // the albums, by year; clicking one opens its panel below its row
        self.draw_grid(&g, v, Sub::Year, texts);
    }

    /// A glossy button, the 2005 kind: a pill lit from above (its upper half brighter, a hard step at the middle, a
    /// bright line along its top edge), a soft shadow under it. Light (the main action) or dark. Returns its right edge.
    unsafe fn gloss_button(&mut self, texts: &mut Vec<Text>, x: f32, y: f32, label: &str, light: bool, click: Click) -> f32 {
        let s = self.s;
        let (h, ic) = (28.0, 11.0);
        let t = w16(label);
        let w = (16.0 + ic + 8.0 + self.text_w(&t, F_SEMI) + 18.0).round();
        let (l, tp, r, b) = (x * s, y * s, (x + w) * s, (y + h) * s);
        let rad = h / 2.0 * s;
        // the shadow: the pill's outline widened in faint steps, a little lower
        for k in 1..=3 {
            let e = k as f32 * 1.5;
            self.rrect(x - e * 0.5, y + 1.0 - e * 0.2, x + w + e * 0.5, y + h + 1.5 + e, h / 2.0 + e, 0x000000, 26);
        }
        if let Some(path) = rrect_path(l, tp, r, b, rad, true, true) {
            let stops: Vec<(f32, u32)> = if light { vec![(0.0, 0xfbfbfb), (0.48, 0xe6e6e6), (0.52, 0xd4d4d4), (1.0, 0xc2c2c2)] } else { vec![(0.0, 0x5c5c5c), (0.48, 0x3c3c3c), (0.52, 0x2f2f2f), (1.0, 0x262626)] };
            let g = ts::LinearGradient::new(ts::Point::from_xy(0.0, tp), ts::Point::from_xy(0.0, b), stops.into_iter().map(|(o, c)| ts::GradientStop::new(o, col(c))).collect(), ts::SpreadMode::Pad, ts::Transform::identity());
            if let Some(shader) = g {
                let mut pnt = ts::Paint::default();
                pnt.shader = shader; pnt.anti_alias = true;
                self.pm().fill_path(&path, &pnt, ts::FillRule::Winding, ts::Transform::identity(), None);
            }
            let edge = if light { painta(0x000000, 130) } else { painta(0xffffff, 46) };
            self.pm().stroke_path(&path, &edge, &ts::Stroke { width: s.max(1.0), ..Default::default() }, ts::Transform::identity(), None);
        }
        // the bright line along the top
        self.rect(x + h / 2.0, y + 1.0, x + w - h / 2.0, y + 1.0 + 1.0 / s, if light { 0xffffff } else { 0x7a7a7a });
        let fg = if light { 0x141414 } else { T1 };
        let icon = if light { &self.ic.play_fill } else { &self.ic.shuffle };
        self.icon(icon, x + 16.0, y + (h - ic) / 2.0, ic, fg);
        let tw = self.text_w(&t, F_SEMI);
        texts.push(Text { s: t, font: F_SEMI, r: (x + 16.0 + ic + 8.0, y, x + 16.0 + ic + 8.0 + tw + 2.0, y + h - 1.0), color: fg, right: false, spacing: false });
        self.hit((x, y, w, h), click);
        x + w
    }

    /// An artist's picture, always round: their own photo when the library has one, else the cover of their first album
    /// that has one, else a head-and-shoulders icon on a quiet disc.
    pub(crate) unsafe fn artist_avatar(&mut self, a: u64, has_pic: bool, x: f32, y: f32, size: f32, opacity: f32) {
        let s = self.s;
        let px = (size * s).round() as u32;
        let (l, t) = ((x * s).round(), (y * s).round());
        let r = px as f32 / 2.0;
        let key = if has_pic { Some(PIC | a) } else { self.lib.artist_first_cover(a) };
        if let Some(k) = key.filter(|&k| self.ensure_thumb(k, px)) {
            let img = &self.thumbs[&(k, px)].img;
            if let Some(path) = ts::PathBuilder::from_circle(l + r, t + r, r) {
                let mut pnt = ts::Paint::default();
                pnt.shader = ts::Pattern::new(img.as_ref(), ts::SpreadMode::Pad, ts::FilterQuality::Nearest, opacity, ts::Transform::from_translate(l, t));
                pnt.anti_alias = true;
                self.pm().fill_path(&path, &pnt, ts::FillRule::Winding, ts::Transform::identity(), None);
            }
            return;
        }
        if let Some(path) = ts::PathBuilder::from_circle(l + r, t + r, r) { self.pm().fill_path(&path, &paint(0x262626, true), ts::FillRule::Winding, ts::Transform::identity(), None); }
        let isz = size * 0.62;
        self.icon(&self.ic.person, x + (size - isz) / 2.0, y + (size - isz) / 2.0, isz, if opacity < 1.0 { 0x4a4a4a } else { 0x5a5a5a });
    }

    /// A stroked arc around (cx, cy): radius and width in DIPs, from `start` degrees clockwise from the top, `sweep` long.
    unsafe fn arc(&mut self, cx: f32, cy: f32, r: f32, w: f32, start: f32, sweep: f32, color: u32, alpha: u8) {
        if sweep <= 0.0 { return; }
        let s = self.s;
        let n = ((sweep / 3.0).ceil() as usize).max(2);
        let mut pb = ts::PathBuilder::new();
        for k in 0..=n {
            let a = (start - 90.0 + sweep * k as f32 / n as f32).to_radians();
            let (x, y) = ((cx + r * a.cos()) * s, (cy + r * a.sin()) * s);
            if k == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
        }
        if let Some(p) = pb.finish() { self.pm().stroke_path(&p, &painta(color, alpha), &ts::Stroke { width: w * s, line_cap: if sweep >= 359.0 { ts::LineCap::Butt } else { ts::LineCap::Round }, ..Default::default() }, ts::Transform::identity(), None); }
    }
    /// Under an artist's picture (the vinyl look): a dark record with grooves around it.
    unsafe fn artist_under(&mut self, cx: f32, cy: f32, r: f32, header: bool) {
        if self.artist_style != 1 { return; }
        let s = self.s;
        let rr = r + if header { 26.0 } else { 4.0 };
        if let Some(p) = ts::PathBuilder::from_circle(cx * s, cy * s, rr * s) { self.pm().fill_path(&p, &paint(0x0b0b0b, true), ts::FillRule::Winding, ts::Transform::identity(), None); }
        let step = if header { 3.2 } else { 2.0 };
        let mut g = r + 2.0;
        while g < rr - 0.8 { self.arc(cx, cy, g, if header { 0.7 } else { 0.6 }, 0.0, 360.0, 0xffffff, 18); g += step; }
        if header { self.arc(cx, cy, r + 14.0, 16.0, 300.0, 70.0, 0xffffff, 9); } // a soft sheen
    }
    /// Over an artist's picture: the groove halo's arc (header, and the chosen row), or the arc meter (how much of the
    /// library is theirs: the artist with the most albums fills the ring).
    unsafe fn artist_over(&mut self, ar: &library::ArtistRow, cx: f32, cy: f32, r: f32, header: bool, on: bool) {
        match self.artist_style {
            0 if header => self.arc(cx, cy, r + 6.0, 1.0, 0.0, 360.0, 0xffffff, 70),
            0 if on => self.arc(cx, cy, r + 3.5, 1.6, 0.0, 270.0, 0xdadada, 230),
            2 => {
                let most = self.lib.artist(0).n_albums.max(1) as f32;
                let share = (ar.n_albums as f32 / most).clamp(0.0, 1.0);
                let (rr, w) = if header { (r + 9.0, 3.0) } else { (r + 3.5, 1.6) };
                self.arc(cx, cy, rr, w, 0.0, 360.0, 0xffffff, if header { 34 } else { 26 });
                self.arc(cx, cy, rr, w, 0.0, (share * 360.0).max(6.0), if header || on { 0xdadada } else { 0xa8a8a8 }, 255);
            }
            _ => {}
        }
    }

    /// The artist header's art, the same behind every artist: dark crystal shards, lit from the upper right, their
    /// lit edges catching a copper (or, facing away, a cool blue) light; quieter toward the left where the name sits,
    /// fading into the page at the bottom. Built once per scale (and only rebuilt for a page wider than it): about a
    /// hundred and fifty filled triangles and their edges, nothing per pixel but the fade of its last rows.
    unsafe fn ensure_hero(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 { return; } // a window too narrow for the page has no band
        if let Some(x) = &self.hero { if x.w == w && x.h == h && x.style == self.artist_style { return; } } // any artist: the art is the same
        let Some(mut img) = ts::Pixmap::new(w.max(1), h.max(1)) else { return };
        let s = self.s;
        let (wd, hd) = (w as f32 / s, h as f32 / s);
        // testing: RT_HEROART=<picture> draws that picture as the header's art (cover-fit, fading out at the bottom)
        if let Some(art) = std::env::var("RT_HEROART").ok().and_then(|p| std::fs::read(p).ok()).and_then(|b| decode_fill(&self.wic, &b, w, h, 0.5)) { img = art; }
        else { shards(&mut img, wd, hd, s); }
        // the fade into the page: the last rows only (premultiplied, so every channel)
        let f0 = (h as f32 * HERO_FADE) as usize;
        for (y, row) in img.data_mut().chunks_exact_mut((w * 4) as usize).enumerate().skip(f0) {
            let m = (1.0 - (y - f0) as f32 / (h as usize - f0).max(1) as f32).max(0.0);
            let lut: [u8; 256] = std::array::from_fn(|v| (v as f32 * m).round() as u8);
            for ch in row.iter_mut() { *ch = lut[*ch as usize]; }
        }
        self.hero = Some(Hero { w, h, img, style: self.artist_style });
    }
}

/// The shards: a Delaunay mesh of scattered points (denser toward the right, where the light falls), each triangle a
/// facet tilted at random and lit by one light from the upper right; the brighter facets' edges drawn in the light's
/// colour with a soft halo. `wd` × `hd` DIPs at scale `s`; the composition sits at the right end (as a page of about
/// 1330 DIPs shows it), so a wider page shows more of its quiet left. Colours are given blue-first: the canvas is BGRA.
fn shards(img: &mut ts::Pixmap, wd: f32, hd: f32, s: f32) {
    let mut seed = std::env::var("RT_SHARDSEED").ok().and_then(|v| v.parse().ok()).unwrap_or(3u32); // testing: RT_SHARDSEED picks another scatter
    let mut rnd = move || { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as f32 / 16777216.0 };
    let n_base = (46.0 * wd / 1328.0).round() as usize;
    let mut pts: Vec<(f32, f32)> = (0..n_base).map(|_| (rnd() * (wd + 200.0) - 100.0, rnd() * (hd + 200.0) - 100.0)).collect();
    let focus = wd - 1328.0 * 0.3;
    pts.extend((0..30).map(|_| (focus + (rnd() - 0.5) * 500.0, rnd() * (hd + 60.0) - 30.0)));
    let light = { let v = [0.55f32, -0.55, 0.62]; let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt(); [v[0] / n, v[1] / n, v[2] / n] };
    let bgr = |r: f32, g: f32, b: f32, a: f32| ts::Color::from_rgba(b.clamp(0.0, 1.0), g.clamp(0.0, 1.0), r.clamp(0.0, 1.0), a.clamp(0.0, 1.0)).unwrap_or(ts::Color::BLACK);
    img.fill(bgr(14.0 / 255.0, 15.0 / 255.0, 18.0 / 255.0, 1.0));
    let mut pm = img.as_mut();
    let mut edges: Vec<(ts::Path, [f32; 3], f32)> = Vec::new();
    for t in delaunay(&pts) {
        let p = [pts[t[0]], pts[t[1]], pts[t[2]]];
        let (nx, ny) = (rnd() * 1.8 - 0.9, rnd() * 1.8 - 0.9);
        let nl_ = (nx * nx + ny * ny + 1.0).sqrt();
        let lit = ((nx * light[0] + ny * light[1] + light[2]) / nl_).max(0.0).powi(4);
        let cx = (p[0].0 + p[1].0 + p[2].0) / 3.0;
        let u = 1.0 - (wd - cx) / 1328.0; // where it is in the composition
        let k = 0.5 + 0.5 * ((u - 0.15) / 0.5).clamp(0.0, 1.0);
        let tint = if nx < 0.0 { [110.0f32, 170.0, 255.0] } else { [255.0f32, 170.0, 90.0] }; // cool facing away, copper toward
        let v = 15.0 + 70.0 * lit * k + 10.0 * k;
        let c = [v + tint[0] * 0.10 * lit * k, v + tint[1] * 0.10 * lit * k, v * 1.06 + tint[2] * 0.10 * lit * k];
        let mut pb = ts::PathBuilder::new();
        pb.move_to(p[0].0 * s, p[0].1 * s); pb.line_to(p[1].0 * s, p[1].1 * s); pb.line_to(p[2].0 * s, p[2].1 * s); pb.close();
        let Some(path) = pb.finish() else { continue };
        let mut paint = ts::Paint::default();
        paint.set_color(bgr(c[0] / 255.0, c[1] / 255.0, c[2] / 255.0, 1.0)); paint.anti_alias = true;
        pm.fill_path(&path, &paint, ts::FillRule::Winding, ts::Transform::identity(), None);
        // a hairline of the same colour closes the seam anti-aliasing leaves between neighbours
        pm.stroke_path(&path, &paint, &ts::Stroke { width: 0.8, ..Default::default() }, ts::Transform::identity(), None);
        if lit > 0.2 { edges.push((path, tint, 0.95 * (lit * 1.6).min(1.0) * k)); }
    }
    // the lit edges over every facet: a soft halo, then the line
    for (path, tint, a) in &edges {
        for (wd_, al) in [(7.0f32, 0.10f32), (3.5, 0.22), (1.0, 1.0)] {
            let mut paint = ts::Paint::default();
            paint.set_color(bgr(tint[0] / 255.0, tint[1] / 255.0, tint[2] / 255.0, a * al)); paint.anti_alias = true;
            pm.stroke_path(path, &paint, &ts::Stroke { width: wd_ * s, line_join: ts::LineJoin::Round, ..Default::default() }, ts::Transform::identity(), None);
        }
    }
}

/// The Delaunay triangulation of a few hundred points at most (Bowyer–Watson): triangles as point indices.
fn delaunay(pts: &[(f32, f32)]) -> Vec<[usize; 3]> {
    let n = pts.len();
    if n < 3 { return Vec::new(); }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(x, y) in pts { x0 = x0.min(x); y0 = y0.min(y); x1 = x1.max(x); y1 = y1.max(y); }
    let (d, mx, my) = ((x1 - x0).max(y1 - y0) * 20.0, (x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let mut p: Vec<(f64, f64)> = pts.iter().map(|&(x, y)| (x as f64, y as f64)).collect();
    p.extend([((mx - d) as f64, (my - d) as f64), (mx as f64, (my + d) as f64), ((mx + d) as f64, (my - d) as f64)]);
    let inside = |t: &[usize; 3], x: f64, y: f64| {
        let (a, b, c) = (p[t[0]], p[t[1]], p[t[2]]);
        let dd = 2.0 * (a.0 * (b.1 - c.1) + b.0 * (c.1 - a.1) + c.0 * (a.1 - b.1));
        if dd.abs() < 1e-12 { return false; }
        let (a2, b2, c2) = (a.0 * a.0 + a.1 * a.1, b.0 * b.0 + b.1 * b.1, c.0 * c.0 + c.1 * c.1);
        let ux = (a2 * (b.1 - c.1) + b2 * (c.1 - a.1) + c2 * (a.1 - b.1)) / dd;
        let uy = (a2 * (c.0 - b.0) + b2 * (a.0 - c.0) + c2 * (b.0 - a.0)) / dd;
        (x - ux).powi(2) + (y - uy).powi(2) < (a.0 - ux).powi(2) + (a.1 - uy).powi(2)
    };
    let mut tris: Vec<[usize; 3]> = vec![[n, n + 1, n + 2]];
    for i in 0..n {
        let (x, y) = p[i];
        let bad: Vec<usize> = (0..tris.len()).filter(|&k| inside(&tris[k], x, y)).collect();
        let has = |t: &[usize; 3], a: usize, b: usize| (0..3).any(|j| (t[j] == a && t[(j + 1) % 3] == b) || (t[j] == b && t[(j + 1) % 3] == a));
        let mut ring: Vec<(usize, usize)> = Vec::new();
        for &k in &bad {
            let t = tris[k];
            for j in 0..3 {
                let (a, b) = (t[j], t[(j + 1) % 3]);
                if !bad.iter().any(|&o| o != k && has(&tris[o], a, b)) { ring.push((a, b)); }
            }
        }
        for &k in bad.iter().rev() { tris.swap_remove(k); }
        tris.extend(ring.into_iter().map(|(a, b)| [a, b, i]));
    }
    tris.retain(|t| t.iter().all(|&v| v < n));
    tris
}
