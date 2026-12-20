//! Home: what came in last and what's been playing, as rows of the Albums grid's covers (a click opens the same slim
//! track panel under its row). Recently added shows the latest batch (one or two rows); Played lately and Most
//! played a row each, once there are plays. Under them, one quiet line: how big the library is, and what needs fixing
//! (albums without a cover, which opens Find cover to walk them). No dates, no greeting, nothing that isn't music.
use crate::*;
use grid::Sub;
use library::{List, Shelf};

/// The tab's number (after the library's own tabs and Playlists).
pub(crate) const HOME: usize = 6;
/// A row's name above its covers, and the room between rows.
const HEAD: f32 = 36.0;
const BETWEEN: f32 = 28.0;
/// The line under the rows.
const FOOT: f32 = 40.0;
/// A tile's rank carries its row (k + 1) from this bit up, so a click knows which row's panel to open.
pub(crate) const ROW_BIT: u32 = 40;
const SHELVES: [(Shelf, &str); 3] = [(Shelf::Added, "Recently added"), (Shelf::Played, "Played lately"), (Shelf::Most, "Most played")];

impl App {
    pub(crate) unsafe fn page_home(&mut self) {
        let (cw, bottom) = (self.content_w(), self.h - BAR);
        let w = cw - 2.0 * PAD;
        let cols = (((w + GAP_X) / (TILE_MIN + GAP_X)).floor() as u64).max(1);
        // the latest batch in whole rows, two at most (Played lately starts on the first screen; the rest are a
        // click away, All recently added)
        let added_rows = self.lib.latest_batch().div_ceil(cols).clamp(1, 2);
        // the rows' grids, one under another (each with its panel when it's the one opened)
        let mut rows: Vec<(usize, Fx, grid::Grid)> = Vec::new();
        let mut y = self.fx(GRID_TOP);
        for (k, &(shelf, _)) in SHELVES.iter().enumerate() {
            let list = List::Home(shelf, if shelf == Shelf::Added { added_rows * cols } else { cols });
            if self.lib.count(list) == 0 { continue; }
            let open = self.home_open.filter(|o| o.0 as usize == k).map(|o| o.1);
            let head = y;
            let mut g = self.grid(list, PAD, y + self.fx(HEAD), w, TILE_MIN, GAP_X, GAP_Y, open);
            g.tag = (k as u64 + 1) << ROW_BIT;
            y = g.bottom + self.fx(BETWEEN);
            rows.push((k, head, g));
        }
        let foot = y;
        // the opened row: its cover stays where it was clicked, and its panel comes into view
        if let Some((k, _)) = self.home_open {
            if let Some((_, _, g)) = rows.iter().find(|r| r.0 == k as usize) {
                self.hold_tile(g, g.list, Region::Main, TOP);
                self.show_open_panel(g, Region::Main, TOP, bottom, GRID_TOP);
            }
        }
        self.scroller(Region::Main, 0.0, TOP, cw, bottom - TOP, foot + self.fx(FOOT + 24.0));
        let v = self.view(Region::Main, TOP, bottom);
        for (k, head, g) in &rows {
            let hy = v.y(*head);
            if hy + HEAD > v.top && hy < v.bottom {
                self.text(Text { s: w16(SHELVES[*k].1), font: F_SIDE_H, r: (PAD, hy, cw - PAD - 200.0, hy + HEAD - 10.0), color: T1, right: false, spacing: false });
                if SHELVES[*k].0 == Shelf::Added {
                    let all = w16("All recently added");
                    let aw = self.text_w(&all, F_SMALL);
                    self.text(Text { s: all, font: F_SMALL, r: (cw - PAD - aw - 2.0, hy, cw - PAD, hy + HEAD - 10.0), color: T2, right: true, spacing: false });
                    self.hit((cw - PAD - aw - 8.0, hy.max(v.top), aw + 12.0, HEAD - 10.0), Click::HomeAll);
                }
            }
            self.draw_grid(g, v, Sub::ArtistYear);
        }
        // the library's size, and what needs fixing
        let fy = v.y(foot);
        if fy + FOOT > v.top && fy < v.bottom {
            let size = format!("{} songs \u{00b7} {} albums \u{00b7} {} artists", thousands(self.lib.n_tracks as usize), thousands(self.lib.n_albums as usize), thousands(self.lib.n_artists as usize));
            let sw = self.text_w(&w16(&size), F_SMALL);
            self.text(Text { s: w16(&size), font: F_SMALL, r: (PAD, fy, PAD + sw + 2.0, fy + 22.0), color: T3, right: false, spacing: false });
            let n = self.lib.n_no_cover();
            if n > 0 {
                let fix = format!("{} album{} without a cover \u{00b7} Find covers", thousands(n as usize), if n == 1 { "" } else { "s" });
                let fw = self.text_w(&w16(&fix), F_SMALL);
                let fx = PAD + sw + 28.0;
                self.text(Text { s: w16(&fix), font: F_SMALL, r: (fx, fy, fx + fw + 2.0, fy + 22.0), color: T2, right: false, spacing: false });
                self.hit((fx - 4.0, fy.max(v.top), fw + 8.0, 22.0), Click::HomeCovers);
            }
        }
        if rows.is_empty() { self.empty(PAD, TOP + GRID_TOP, w, "albums"); }
    }
}
