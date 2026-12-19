//! Playlists: the user's own (made here) and the .m3u / .m3u8 files found in the music folders (read again on every
//! scan). Both live in the library database (playlists, playlist_tracks) and are carried over a rescan by file path,
//! like hearts. The Playlists tab: the list on the left (the Artists tab's), the chosen playlist's tracks on the right
//! (the Tracks tab's table); "Add to playlist" in every track's right-click menu; names typed in place, the way the
//! search box takes them (a buffer and a caret, no edit control, no dialog).
//! Above them, lists the library makes itself (smart lists: recently added, most played…; and, when they hold
//! something, the library-health lists: missing tags, no cover, possible duplicates, unreadable files), and saved
//! searches (a playlist whose tracks are a search's, always up to date). Those can be played and queued, not edited.
use crate::*;
use library::{norm, Smart};
use rusqlite::{params, Connection};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

pub(crate) const TAB: usize = 4;
/// Click::Track's list number for a playlist's rows.
pub(crate) const LIST: u8 = 3;
/// The Add to playlist submenu's rows, numbered after the menu's own (Hot::Ctx, Click::CtxItem).
pub(crate) const SUB: usize = 1 << 16;
const ROW_LIST: f32 = 34.0; // the list (the Artists tab's rows)
const ROW_TRK: f32 = 32.0; // the table (the Tracks tab's rows)
const HEAD_Y: f32 = TOP + 18.0; // the playlist's name
/// Where the table's rows start (under the name, its line and the column names).
pub(crate) const PL_HEAD: f32 = HEAD_Y + 70.0 + 32.0;
const SUB_W: f32 = 230.0; // the submenu's narrowest (it widens for long names, up to SUB_MAX)
const SUB_MAX: f32 = 420.0;
const ITEM_H: f32 = 32.0;
const NAME_MAX: usize = 120;
const BLINK: u32 = 530;
const TIMER: usize = 21; // the name field's caret (an unclaimed id: the window redraws on it)

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS playlists(id INTEGER PRIMARY KEY, name TEXT, created INTEGER, src TEXT DEFAULT '', edited INTEGER DEFAULT 0, hidden INTEGER DEFAULT 0);
CREATE TABLE IF NOT EXISTS playlist_tracks(playlist INTEGER, chunk INTEGER, ids BLOB, PRIMARY KEY(playlist, chunk)) WITHOUT ROWID;";
/// A playlist's tracks are kept CHUNK to a row, packed (4-byte ids): position p is in row p / CHUNK. A screenful reads a
/// row or two, and taking a track out near the top of a long playlist rewrites a few rows, not every position after it.
const CHUNK: u64 = 1024;

/// A playlist as the list shows it. src: the .m3u it was read from ("" for the user's own; "search:…" a saved search).
#[derive(Clone)]
pub(crate) struct PlRow { pub id: u64, pub name: String, pub n: u64, pub src: String, pub kind: Kind }
/// What a list is: the user's (or an imported .m3u), a smart list, a saved search, the scan's unreadable files.
#[derive(Clone, PartialEq)]
pub(crate) enum Kind { User, Smart(Smart), Search(String), Unreadable }
/// Ids of the lists the library makes (far above any playlist's).
const SMART_ID: u64 = 1 << 40;
const UNREADABLE_ID: u64 = SMART_ID + 100;
/// The most tracks a made list holds.
const MADE_MAX: u64 = 100_000;
/// A line of the list: a heading, "New playlist", or a list.
enum Entry { Head(&'static str), New, Pl(PlRow) }

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum PlClick { Row(u64), New, Play, Field }

/// A name being typed: a new playlist's (in the submenu) or a rename (in the page's header).
#[derive(PartialEq)]
enum Target { Rename(u64), Menu }
struct Edit { target: Target, text: Vec<u16>, caret: usize, sel_all: bool, t: Instant }
/// Rows being dragged to a new place: where the press was, whether it has moved yet, the gap it would drop into.
struct RowDrag { x0: f32, y0: f32, track: u64, pos: u64, moved: bool, to: Option<u64> }

pub(crate) struct PlState {
    rows: RefCell<Option<Rc<Vec<PlRow>>>>, // every playlist (deleted imports left out), by name; None: read again
    sel: Option<u64>,                      // the chosen playlist (else the first)
    edit: Option<Edit>,
    sub: bool,                  // the Add to playlist submenu is open
    ctx_pl: Option<u64>,        // the playlist a list row's menu is about
    ctx_row: Option<(u64, u64)>, // the playlist row a track menu was opened on: (track, position)
    drag: Option<RowDrag>,
    ready: bool,                // tables made, the last choice read back
    test_sub: bool,             // RT_PLSUB: the bench shows the submenu open
    fits: RefCell<HashMap<(Vec<u16>, usize, u32), Vec<u16>>>, // names shortened in the middle, by (name, font, width)
    secs: RefCell<HashMap<u64, f64>>, // playlists' total lengths, summed when shown
    made: RefCell<HashMap<u64, Rc<Vec<u64>>>>, // the made lists' tracks (smart, saved searches), until something changes
}
impl PlState {
    pub(crate) fn new() -> PlState {
        let env = |k: &str| std::env::var(k).ok();
        let mut st = PlState { rows: RefCell::default(), sel: env("RT_PL").and_then(|v| v.parse().ok()), edit: None, sub: false, ctx_pl: None, ctx_row: None, drag: None, ready: false, test_sub: env("RT_PLSUB").is_some(), fits: RefCell::default(), secs: RefCell::default(), made: RefCell::default() };
        if env("RT_PLRENAME").is_some() { st.edit = Some(Edit { target: Target::Rename(u64::MAX), text: Vec::new(), caret: 0, sel_all: false, t: Instant::now() }); }
        st
    }
}

/// Icons of this page, made once (their addresses key the icon sprite cache).
pub(crate) struct Icons { list: icons::Icon, plus: icons::Icon, pub(crate) more: icons::Icon, added: icons::Icon, most: icons::Icon, recent: icons::Icon, never: icons::Icon, heart: icons::Icon, star: icons::Icon, warn: icons::Icon, search: icons::Icon }
pub(crate) fn ics() -> &'static Icons {
    static I: std::sync::OnceLock<Icons> = std::sync::OnceLock::new();
    I.get_or_init(|| Icons {
        list: icons::stroke("M3.5 6.5h11M3.5 11.5h11M3.5 16.5h6.5", 1.6, 24.0).no_round_join().with(icons::stroke("M19.5 17.2V8.2l2.2.9", 1.5, 24.0)).with(icons::circle(17.4, 17.4, 2.2, None, 24.0)),
        plus: icons::stroke("M12 5.5v13M5.5 12h13", 1.6, 24.0),
        more: icons::stroke("M3.8 2l3 3-3 3", 1.3, 10.0),
        added: icons::stroke("M12 4v10M8 10.5l4 3.8 4-3.8M5 19.5h14", 1.6, 24.0),
        most: icons::stroke("M5.5 19V13M10 19V8M14.5 19V11M19 19V5.5", 1.7, 24.0),
        recent: icons::circle(12.0, 12.0, 8.0, Some(1.6), 24.0).with(icons::stroke("M12 7.8V12l3 2", 1.6, 24.0)),
        never: icons::circle(12.0, 12.0, 8.0, Some(1.6), 24.0).with(icons::stroke("M6.4 6.4l11.2 11.2", 1.6, 24.0)),
        heart: icons::stroke("M12 19.5s-7-4.3-7-9.4A3.9 3.9 0 0 1 12 8a3.9 3.9 0 0 1 7 2.1c0 5.1-7 9.4-7 9.4z", 1.6, 24.0),
        star: icons::stroke("M12 4.5l2.3 4.8 5.2.7-3.8 3.6.9 5.2L12 16.3l-4.6 2.5.9-5.2-3.8-3.6 5.2-.7z", 1.5, 24.0),
        warn: icons::stroke("M12 4.8L20.5 19H3.5zM12 10v4.2M12 16.6v.1", 1.6, 24.0),
        search: icons::circle(10.5, 10.5, 5.8, Some(1.6), 24.0).with(icons::stroke("M14.8 14.8l4.7 4.7", 1.6, 24.0)),
    })
}

// ---------- storage

fn now() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }
fn load(db: &Connection) -> Vec<PlRow> {
    // the counts from the rows' sizes (the lengths, which only the playlist on show needs, are summed apart)
    db.prepare("SELECT p.id, p.name, p.src, (SELECT coalesce(sum(length(pt.ids)), 0) / 4 FROM playlist_tracks pt WHERE pt.playlist = p.id) FROM playlists p
            WHERE p.hidden = 0 ORDER BY p.name COLLATE NOCASE, p.id")
        .and_then(|mut s| s.query_map([], |r| {
            let src = r.get::<_, Option<String>>(2)?.unwrap_or_default();
            let kind = match src.strip_prefix("search:") { Some(q) => Kind::Search(q.to_string()), None => Kind::User };
            Ok(PlRow { id: r.get::<_, i64>(0)? as u64, name: r.get(1)?, src, n: r.get::<_, i64>(3)? as u64, kind })
        })?.collect())
        .unwrap_or_default()
}
fn unpack(b: &[u8], out: &mut Vec<u64>) { out.extend(b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as u64)); }
/// A playlist's tracks at positions [a, b): the row or two that hold them.
fn range(db: &Connection, pl: u64, a: u64, b: u64) -> Vec<u64> {
    if b <= a { return Vec::new(); }
    let c0 = a / CHUNK;
    let mut v = Vec::new();
    if let Ok(mut st) = db.prepare_cached("SELECT ids FROM playlist_tracks WHERE playlist = ?1 AND chunk >= ?2 AND chunk <= ?3 ORDER BY chunk") {
        if let Ok(rows) = st.query_map(params![pl as i64, c0 as i64, ((b - 1) / CHUNK) as i64], |r| r.get::<_, Vec<u8>>(0)) { for r in rows.flatten() { unpack(&r, &mut v); } }
    }
    let (lo, hi) = ((a - c0 * CHUNK) as usize, ((b - c0 * CHUNK) as usize).min(v.len()));
    if lo >= hi { return Vec::new(); }
    v.truncate(hi);
    v.split_off(lo)
}
/// Positions from.. become `tail`, and the playlist ends after it (in the caller's transaction).
fn put(db: &Connection, pl: u64, from: u64, tail: &[u64]) -> rusqlite::Result<()> {
    let c0 = from / CHUNK;
    let mut seq = range(db, pl, c0 * CHUNK, from); // the start of the first row rewritten stays
    seq.extend_from_slice(tail);
    db.execute("DELETE FROM playlist_tracks WHERE playlist = ?1 AND chunk >= ?2", params![pl as i64, c0 as i64])?;
    let mut st = db.prepare_cached("INSERT INTO playlist_tracks(playlist, chunk, ids) VALUES(?1, ?2, ?3)")?;
    for (k, part) in seq.chunks(CHUNK as usize).enumerate() {
        let b: Vec<u8> = part.iter().flat_map(|&t| (t as u32).to_le_bytes()).collect();
        st.execute(params![pl as i64, (c0 + k as u64) as i64, b])?;
    }
    Ok(())
}
/// One change made in the window, in its own transaction. An imported playlist changed here becomes the user's to keep
/// (its file isn't read over it again).
fn write(db: &Connection, pl: u64, from: u64, tail: &[u64]) {
    let _ = db.execute_batch("BEGIN");
    let _ = put(db, pl, from, tail);
    let _ = db.execute("UPDATE playlists SET edited = 1 WHERE id = ?1 AND src != ''", [pl as i64]);
    let _ = db.execute_batch("COMMIT");
}
/// The total length of some tracks: read in batches, each distinct track once (times how often it's there).
fn total_secs(db: &Connection, ids: &[u64]) -> f64 {
    let mut count: HashMap<u64, u32> = HashMap::new();
    for &t in ids { *count.entry(t).or_default() += 1; }
    let keys: Vec<u64> = count.keys().copied().collect();
    let mut sum = 0.0;
    for part in keys.chunks(4000) {
        let list = part.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",");
        if let Ok(mut st) = db.prepare(&format!("SELECT id, secs FROM tracks WHERE id IN ({list})")) {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, f64>(1)?))) { for (id, x) in rows.flatten() { sum += x * count[&id] as f64; } }
        }
    }
    sum
}

impl App {
    /// The library was replaced (a rescan): read everything again (the chosen playlist keeps its id across scans).
    pub(crate) fn pl_reset(&mut self) {
        self.end_edit(false);
        self.pl_changed(); self.pl.drag = None; self.pl.sub = false; self.pl.ready = false;
    }
    fn pl_ready(&mut self) {
        if self.pl.ready { return; }
        self.pl.ready = true;
        let _ = self.lib.db.execute_batch(SCHEMA);
        if self.pl.sel.is_none() { self.pl.sel = self.lib.load_state().get("playlist").and_then(|v| v.parse().ok()); }
    }
    /// Every list: the made ones first (their counts known), then the playlists (saved searches counted too).
    fn pl_all(&self) -> Rc<Vec<PlRow>> {
        if let Some(r) = &*self.pl.rows.borrow() { return r.clone(); }
        let mut v: Vec<PlRow> = Smart::ALL.iter().enumerate().map(|(k, &sm)| {
            let id = SMART_ID + k as u64;
            PlRow { id, name: sm.name().into(), n: self.made(id, &Kind::Smart(sm)).len() as u64, src: String::new(), kind: Kind::Smart(sm) }
        }).filter(|r| !matches!(r.kind, Kind::Smart(sm) if sm.health() && r.n == 0)).collect();
        let bad = self.lib.problems().len() as u64;
        if bad > 0 { v.push(PlRow { id: UNREADABLE_ID, name: "Unreadable files".into(), n: bad, src: String::new(), kind: Kind::Unreadable }); }
        for mut r in load(&self.lib.db) {
            if let Kind::Search(_) = &r.kind { r.n = self.made(r.id, &r.kind.clone()).len() as u64; }
            v.push(r);
        }
        let r = Rc::new(v);
        *self.pl.rows.borrow_mut() = Some(r.clone());
        r
    }
    /// A made list's tracks (cached until something changes).
    fn made(&self, id: u64, kind: &Kind) -> Rc<Vec<u64>> {
        if let Some(v) = self.pl.made.borrow().get(&id) { return v.clone(); }
        let v = Rc::new(match kind { Kind::Smart(sm) => self.lib.smart(*sm, MADE_MAX), Kind::Search(q) => self.lib.query_tracks(q, MADE_MAX), _ => Vec::new() });
        self.pl.made.borrow_mut().insert(id, v.clone());
        v
    }
    fn pl_changed(&self) { *self.pl.rows.borrow_mut() = None; self.pl.secs.borrow_mut().clear(); }
    /// Plays, hearts or stars changed: the smart lists are made again when next shown.
    pub(crate) fn pl_smart_changed(&self) { self.pl.made.borrow_mut().clear(); self.pl_changed(); }
    fn kind_of(&self, id: u64) -> Kind { self.pl_all().iter().find(|r| r.id == id).map(|r| r.kind.clone()).unwrap_or(Kind::User) }
    /// Tracks went into a playlist (`plus`) or out of it: its row and total time are patched (nothing is read again).
    fn pl_patch(&self, id: u64, plus: bool, tracks: &[u64]) {
        let (dn, ds) = (tracks.len() as i64, total_secs(&self.lib.db, tracks));
        let (dn, ds) = if plus { (dn, ds) } else { (-dn, -ds) };
        let mut c = self.pl.rows.borrow_mut();
        if let Some(rows) = c.as_mut() { let mut v = (**rows).clone(); for r in v.iter_mut().filter(|r| r.id == id) { r.n = (r.n as i64 + dn).max(0) as u64; } *rows = Rc::new(v); }
        if let Some(x) = self.pl.secs.borrow_mut().get_mut(&id) { *x = (*x + ds).max(0.0); }
    }
    /// The total length of a playlist (summed once, kept until it changes).
    fn pl_secs(&self, id: u64) -> f64 {
        if let Some(&v) = self.pl.secs.borrow().get(&id) { return v; }
        let v = total_secs(&self.lib.db, &self.pl_tracks(id));
        self.pl.secs.borrow_mut().insert(id, v);
        v
    }
    /// The playlists the list shows: all of them, or those whose name matches the search.
    fn pl_shown(&self) -> Vec<PlRow> {
        let all = self.pl_all();
        let words = self.sq.marks();
        if words.is_empty() { return (*all).clone(); }
        all.iter().filter(|r| { let n = norm(&r.name); words.iter().all(|w| n.contains(w.as_str())) }).cloned().collect()
    }
    /// The list the page shows: the chosen one if it's in the list, else the first playlist, else the first list.
    fn pl_cur(&self) -> Option<PlRow> {
        let shown = self.pl_shown();
        shown.iter().find(|r| Some(r.id) == self.pl.sel).or(shown.iter().find(|r| matches!(r.kind, Kind::User | Kind::Search(_)))).or(shown.first()).cloned()
    }
    /// The left list's lines: the smart lists, the health lists, then "New playlist" and the playlists.
    fn pl_entries(&self) -> Vec<Entry> {
        let shown = self.pl_shown();
        let mut out = Vec::new();
        let smart: Vec<&PlRow> = shown.iter().filter(|r| matches!(r.kind, Kind::Smart(s) if !s.health())).collect();
        if !smart.is_empty() { out.push(Entry::Head("SMART LISTS")); out.extend(smart.into_iter().cloned().map(Entry::Pl)); }
        let health: Vec<&PlRow> = shown.iter().filter(|r| matches!(r.kind, Kind::Smart(s) if s.health()) || r.kind == Kind::Unreadable).collect();
        if !health.is_empty() { out.push(Entry::Head("LIBRARY HEALTH")); out.extend(health.into_iter().cloned().map(Entry::Pl)); }
        out.push(Entry::Head("PLAYLISTS"));
        out.push(Entry::New);
        out.extend(shown.iter().filter(|r| matches!(r.kind, Kind::User | Kind::Search(_))).cloned().map(Entry::Pl));
        out
    }
    /// Rows [a, b) of a list.
    fn pl_range(&self, r: &PlRow, a: u64, b: u64) -> Vec<u64> {
        match &r.kind {
            Kind::User => range(&self.lib.db, r.id, a, b),
            Kind::Unreadable => Vec::new(),
            k => { let v = self.made(r.id, k); let n = v.len() as u64; v[a.min(n) as usize..b.min(n) as usize].to_vec() }
        }
    }
    pub(crate) fn pl_len(&self) -> u64 { self.pl_cur().map_or(0, |r| r.n) }
    /// Rows [a, b) of the playlist on show (a Shift+click's range).
    pub(crate) fn pl_ids(&self, a: u64, b: u64) -> Vec<u64> { self.pl_cur().map_or(Vec::new(), |r| self.pl_range(&r, a, b)) }
    fn pl_tracks(&self, pl: u64) -> Vec<u64> {
        match self.kind_of(pl) { Kind::User => range(&self.lib.db, pl, 0, i64::MAX as u64), Kind::Unreadable => Vec::new(), k => (*self.made(pl, &k)).clone() }
    }
    /// A name too long for `w` DIPs keeps its start and its last word or two ("Various Artists - Dragon Ball G… Disc
    /// 1"): playlists made from files are often told apart only by how their names end.
    unsafe fn fit_middle(&self, s: &str, font: usize, w: f32) -> Vec<u16> {
        let full = w16(s);
        if self.text_w(&full, font) <= w { return full; }
        let key = (full.clone(), font, w.to_bits());
        if let Some(v) = self.pl.fits.borrow().get(&key) { return v.clone(); }
        let ch: Vec<char> = s.chars().collect();
        let n = ch.len();
        // the end kept: from the first space whose rest is at most 14 characters, else the last 8 characters
        let cut = (n.saturating_sub(15)..n).find(|&i| ch[i] == ' ').map(|i| i + 1).unwrap_or(n.saturating_sub(8));
        let tail: String = ch[cut..].iter().collect();
        let make = |k: usize| w16(&format!("{}\u{2026} {}", ch[..k].iter().collect::<String>().trim_end(), tail));
        let (mut lo, mut hi) = (0usize, cut);
        while lo < hi { let mid = (lo + hi + 1) / 2; if self.text_w(&make(mid), font) <= w { lo = mid } else { hi = mid - 1 } }
        let v = if lo == 0 { full } else { make(lo) };
        let mut c = self.pl.fits.borrow_mut();
        if c.len() > 512 { c.clear(); }
        c.insert(key, v.clone());
        v
    }
    pub(crate) fn pl_count_label(&self) -> String { let n = self.pl_shown().iter().filter(|r| matches!(r.kind, Kind::User | Kind::Search(_))).count(); format!("{} playlist{}", thousands(n), if n == 1 { "" } else { "s" }) }
    /// A search kept as a list that stays up to date (the search box's "Save as smart playlist").
    pub(crate) fn pl_save_search(&mut self, q: &str) {
        let q = q.trim().to_string();
        if q.is_empty() { return; }
        self.pl_ready();
        let _ = self.lib.db.execute("INSERT INTO playlists(name, created, src) VALUES(?1, ?2, ?3)", params![q, now(), format!("search:{q}")]);
        let id = self.lib.db.last_insert_rowid() as u64;
        self.pl_changed();
        self.select_tab(TAB);
        self.query.clear(); self.caret = 0; self.sb.anchor = None; self.apply_query();
        self.pl_choose(id);
        self.pl_reveal(id);
    }

    fn pl_choose(&mut self, id: u64) {
        if self.pl.sel == Some(id) { return; }
        self.jump(Region::Main, 0); self.selected.clear(); self.anchor = None;
        self.pl.sel = Some(id);
        self.lib.save_state(&[("playlist", id.to_string())]);
    }
    /// The list scrolled so the chosen playlist's row is in view (a few rows below the top when it wasn't).
    fn pl_reveal(&mut self, id: u64) {
        let Some(k) = self.pl_entries().iter().position(|e| matches!(e, Entry::Pl(r) if r.id == id)) else { return };
        let (y0, step) = (self.fx(10.0), self.fx(ROW_LIST));
        let row = y0 + k as Fx * step;
        let view = self.fx(self.h - BAR - TOP);
        let p = self.pos[Region::List as usize];
        if row < p || row + step > p + view { self.jump(Region::List, (row - 3 * step).max(0)); }
    }
    fn fresh_name(&self) -> String {
        let all = self.pl_all();
        let all: Vec<&PlRow> = all.iter().filter(|r| matches!(r.kind, Kind::User | Kind::Search(_))).collect();
        let taken = |n: &str| all.iter().any(|r| r.name.eq_ignore_ascii_case(n));
        if !taken("New playlist") { return "New playlist".into(); }
        (2..).map(|k| format!("New playlist {k}")).find(|n| !taken(n)).unwrap_or_default()
    }
    fn pl_create(&mut self, name: &str, tracks: &[u64]) -> u64 {
        self.pl_ready();
        let db = &self.lib.db;
        let _ = db.execute("INSERT INTO playlists(name, created) VALUES(?1, ?2)", params![name, now()]);
        let id = db.last_insert_rowid() as u64;
        if !tracks.is_empty() { write(db, id, 0, tracks); }
        self.pl_changed();
        id
    }
    fn pl_append(&mut self, pl: u64, tracks: &[u64]) {
        if tracks.is_empty() { return; }
        let n = self.pl_all().iter().find(|r| r.id == pl).map_or(0, |r| r.n);
        write(&self.lib.db, pl, n, tracks);
        self.pl_patch(pl, true, tracks);
    }
    /// Takes the chosen tracks out of the playlist on show (every place they are in it).
    fn pl_remove(&mut self, tracks: &HashSet<u64>) {
        let Some(cur) = self.pl_cur().filter(|c| c.kind == Kind::User) else { return };
        let all = self.pl_tracks(cur.id);
        let Some(a) = all.iter().position(|t| tracks.contains(t)) else { return };
        // from the first one taken out, the rest moves up
        let (gone, keep): (Vec<u64>, Vec<u64>) = all[a..].iter().partition(|t| tracks.contains(t));
        write(&self.lib.db, cur.id, a as u64, &keep);
        self.selected.clear(); self.anchor = None;
        self.pl_patch(cur.id, false, &gone);
    }
    fn pl_delete(&mut self, id: u64) {
        let shown = self.pl_shown();
        let at = shown.iter().position(|r| r.id == id);
        let db = &self.lib.db;
        let _ = db.execute_batch("BEGIN");
        let _ = db.execute("DELETE FROM playlist_tracks WHERE playlist = ?1", [id as i64]);
        // an imported one is only hidden, so the next scan doesn't bring it back
        let _ = db.execute("UPDATE playlists SET hidden = 1 WHERE id = ?1 AND src != ''", [id as i64]);
        let _ = db.execute("DELETE FROM playlists WHERE id = ?1 AND src = ''", [id as i64]);
        let _ = db.execute_batch("COMMIT");
        self.pl_changed();
        // the one after it is chosen (the one before, for the last)
        if self.pl.sel == Some(id) || self.pl.sel.is_none() {
            let next = at.and_then(|k| shown.get(k + 1).or(if k > 0 { shown.get(k - 1) } else { None })).map(|r| r.id);
            self.pl.sel = next;
            self.selected.clear(); self.anchor = None; self.jump(Region::Main, 0);
        }
    }
    fn pl_rename(&mut self, id: u64, name: &str) {
        let name = name.trim();
        if name.is_empty() { return; }
        let _ = self.lib.db.execute("UPDATE playlists SET name = ?2, edited = 1 WHERE id = ?1", params![id as i64, name]);
        self.pl_changed();
    }
    fn pl_play(&mut self, pl: u64, at: u64) { let ids = self.pl_tracks(pl); self.play_list(ids, at as usize); }

    // ---------- names typed in place

    fn start_edit(&mut self, target: Target, text: &str) {
        let text = w16(text);
        self.pl.edit = Some(Edit { target, caret: text.len(), sel_all: !text.is_empty(), text, t: Instant::now() });
        self.focus = false;
        unsafe { SetTimer(self.hwnd, TIMER, BLINK, None); }
    }
    fn end_edit(&mut self, keep: bool) {
        let Some(e) = self.pl.edit.take() else { return };
        unsafe { let _ = KillTimer(self.hwnd, TIMER); }
        if !keep { return; }
        let name = String::from_utf16_lossy(&e.text);
        match e.target {
            Target::Rename(id) => self.pl_rename(id, &name),
            Target::Menu => {
                let Some(m) = self.ctx.take() else { return };
                let name = if name.trim().is_empty() { self.fresh_name() } else { name.trim().to_string() };
                self.pl_create(&name, &m.tracks);
                self.pl.sub = false;
            }
        }
    }
    fn caret_on(e: &Edit) -> bool { e.t.elapsed().as_millis() / BLINK as u128 % 2 == 0 }

    /// Keys before anything else: a name being typed takes them all; on this page, Delete takes the chosen rows out
    /// and Enter plays from the first of them. None: not ours.
    pub(crate) fn pl_key(&mut self, vk: u16, ctrl: bool) -> Option<bool> {
        let k = VIRTUAL_KEY(vk);
        if self.pl.edit.as_ref().is_some_and(|e| e.target == Target::Menu) && self.ctx.is_none() { self.end_edit(false); }
        if self.pl.edit.is_some() && matches!(k, VK_RETURN | VK_ESCAPE) { self.end_edit(k == VK_RETURN); return Some(true); }
        if let Some(e) = &mut self.pl.edit {
            e.t = Instant::now();
            match k {
                VK_BACK => { if e.sel_all { e.text.clear(); e.caret = 0; } else if e.caret > 0 {
                    let from = if ctrl { let mut i = e.caret; while i > 0 && e.text[i - 1] == 32 { i -= 1; } while i > 0 && e.text[i - 1] != 32 { i -= 1; } i } else { e.caret - 1 };
                    e.text.drain(from..e.caret); e.caret = from; } e.sel_all = false; }
                VK_DELETE => { if e.sel_all { e.text.clear(); e.caret = 0; } else if e.caret < e.text.len() { e.text.remove(e.caret); } e.sel_all = false; }
                VK_LEFT => { e.caret = if e.sel_all { 0 } else { e.caret.saturating_sub(1) }; e.sel_all = false; }
                VK_RIGHT => { e.caret = if e.sel_all { e.text.len() } else { (e.caret + 1).min(e.text.len()) }; e.sel_all = false; }
                VK_HOME => { e.caret = 0; e.sel_all = false; }
                VK_END => { e.caret = e.text.len(); e.sel_all = false; }
                VK_A if ctrl => e.sel_all = !e.text.is_empty(),
                _ => return Some(false),
            }
            unsafe { SetTimer(self.hwnd, TIMER, BLINK, None); }
            return Some(true);
        }
        // only a choice made in this table (not one left from another tab)
        if self.tab != TAB || self.focus || self.goto.is_some() || self.ctx.is_some() || self.selected.is_empty() || !matches!(self.anchor, Some((LIST, _))) { return None; }
        match k {
            VK_DELETE => { if !self.pl_cur().is_some_and(|c| c.kind == Kind::User) { return None; } let s = self.selected.clone(); self.pl_remove(&s); Some(true) }
            VK_RETURN => {
                let cur = self.pl_cur()?;
                let at = self.pl_tracks(cur.id).iter().position(|t| self.selected.contains(t)).unwrap_or(0);
                self.pl_play(cur.id, at as u64);
                Some(true)
            }
            _ => None,
        }
    }
    pub(crate) fn pl_char(&mut self, ch: u16) -> Option<bool> {
        let e = self.pl.edit.as_mut()?;
        if ch < 32 || ch == 127 { return Some(false); }
        if e.sel_all { e.text.clear(); e.caret = 0; e.sel_all = false; }
        if e.text.len() >= NAME_MAX { return Some(false); }
        e.text.insert(e.caret, ch);
        e.caret += 1;
        e.t = Instant::now();
        unsafe { SetTimer(self.hwnd, TIMER, BLINK, None); }
        Some(true)
    }

    // ---------- pointer

    pub(crate) fn pl_click(&mut self, c: PlClick) {
        match c {
            PlClick::Row(id) => self.pl_choose(id),
            PlClick::New => {
                // a search would hide the new one: it's cleared
                if !self.query.is_empty() { self.query.clear(); self.caret = 0; self.sb.anchor = None; self.apply_query(); }
                let name = self.fresh_name();
                let id = self.pl_create(&name, &[]);
                self.pl_choose(id);
                self.pl_reveal(id);
                self.start_edit(Target::Rename(id), &name);
            }
            PlClick::Play => { if let Some(r) = self.pl_cur() { self.pl_play(r.id, 0); } }
            PlClick::Field => {}
        }
    }
    /// Mouse down: a name being typed is kept when the press is anywhere but its field (a new one in the menu is
    /// dropped with the menu); a press on a playlist row may become a drag. True when the frame must be redrawn.
    pub(crate) fn pl_press(&mut self, x: f32, y: f32, c: Option<Click>) -> bool {
        let mut changed = false;
        if let Some(e) = &self.pl.edit {
            let on_field = match e.target { Target::Rename(_) => c == Some(Click::Pl(PlClick::Field)), Target::Menu => c == Some(Click::CtxItem(SUB)) };
            if !on_field { let keep = matches!(e.target, Target::Rename(_)); self.end_edit(keep); changed = true; }
        }
        if let Some(Click::Track(t, i, LIST)) = c {
            let key = |k: VIRTUAL_KEY| unsafe { GetKeyState(k.0 as i32) } < 0;
            if !key(VK_CONTROL) && !key(VK_SHIFT) && !self.menu && self.ctx.is_none() && self.pl_cur().is_some_and(|c| c.kind == Kind::User) {
                self.drag = Some(Drag::Rows);
                self.pl.drag = Some(RowDrag { x0: x, y0: y, track: t, pos: i, moved: false, to: None });
            }
        }
        changed
    }
    /// A row drag: past a few DIPs it picks the rows up (the pressed one alone when it wasn't chosen); the gap under the
    /// pointer is where they'd go. Near the table's edges it scrolls.
    pub(crate) fn pl_drag_to(&mut self, x: f32, y: f32) {
        let Some(d) = &mut self.pl.drag else { return };
        if !d.moved {
            if (x - d.x0).abs() < 4.0 && (y - d.y0).abs() < 4.0 { return; }
            d.moved = true;
            let (t, i) = (d.track, d.pos);
            if !self.selected.contains(&t) { self.selected.clear(); self.selected.insert(t); self.anchor = Some((LIST, i)); }
        }
        let bottom = self.h - BAR;
        if y < PL_HEAD + 16.0 { self.wheel(Region::Main, 0.25); } else if y > bottom - 16.0 { self.wheel(Region::Main, -0.25); }
        let n = self.pl_len();
        let at = self.pos[Region::Main as usize] + self.fx(y.clamp(PL_HEAD, bottom) - PL_HEAD);
        let step = self.fx(ROW_TRK);
        let to = ((at + step / 2).div_euclid(step)).clamp(0, n as Fx) as u64;
        if let Some(d) = &mut self.pl.drag { d.to = Some(to); }
    }
    /// The button went up after a press on a row: true when it was a drag (the rows moved), false for a plain click.
    /// A row drag left the window and became a drag of the files: no reordering.
    pub(crate) fn pl_drag_cancel(&mut self) { self.pl.drag = None; }
    pub(crate) fn pl_drop(&mut self) -> bool {
        let Some(d) = self.pl.drag.take() else { return false };
        if !d.moved { return false; }
        let (Some(to), Some(cur)) = (d.to, self.pl_cur()) else { return true };
        let all = self.pl_tracks(cur.id);
        let to = to as usize;
        let (mut moving, mut rest, mut before) = (Vec::new(), Vec::new(), 0usize);
        for (k, &t) in all.iter().enumerate() {
            if self.selected.contains(&t) { moving.push(t); } else { if k < to { before += 1; } rest.push(t); }
        }
        if moving.is_empty() { return true; }
        let mut out = rest;
        let n_moving = moving.len();
        out.splice(before..before, moving);
        // written from the first place that changed (the same tracks: the counts and lengths stand)
        if let Some(a) = (0..out.len()).find(|&k| out[k] != all[k]) { write(&self.lib.db, cur.id, a as u64, &out[a..]); }
        // a Shift+click extends from where the rows now are
        if n_moving > 0 { self.anchor = Some((LIST, before as u64)); }
        true
    }
    /// A double click on a playlist's row: the playlist plays from there.
    pub(crate) fn pl_play_at(&mut self, at: u64) { if let Some(r) = self.pl_cur() { self.pl_play(r.id, at); } }

    // ---------- the right-click menus

    /// A track's menu: "Add to playlist" after the queue items; on a playlist's own rows, "Remove from playlist" last
    /// and the tracks in the playlist's order. Returns the tracks the menu acts on.
    pub(crate) fn pl_ctx(&mut self, items: &mut Vec<(&'static str, Act)>, tracks: Vec<u64>, x: f32, y: f32) -> Vec<u64> {
        self.pl_ready();
        self.pl.sub = false; self.pl.ctx_pl = None; self.pl.ctx_row = None;
        if self.pl.edit.as_ref().is_some_and(|e| e.target == Target::Menu) { self.end_edit(false); }
        let at = items.iter().position(|i| i.1 == Act::Queue).map_or(items.len(), |k| k + 1);
        items.insert(at, ("Add to playlist", Act::AddTo));
        let Some(Click::Track(t, i, LIST)) = self.click_at(x, y) else { return tracks };
        if self.pl_cur().is_some_and(|c| c.kind == Kind::User) { items.push(("Remove from playlist", Act::Unlist)); }
        self.pl.ctx_row = Some((t, i));
        if tracks.len() < 2 { return tracks; }
        let Some(cur) = self.pl_cur() else { return tracks };
        let mut seen = HashSet::new();
        self.pl_tracks(cur.id).into_iter().filter(|t| self.selected.contains(t) && seen.insert(*t)).collect()
    }
    /// A playlist's own menu (a right-click on its row, which chooses it): play it, rename it, delete it.
    pub(crate) fn pl_list_ctx(&mut self, c: PlClick, x: f32, y: f32) -> bool {
        let PlClick::Row(id) = c else { return self.ctx.take().is_some() };
        self.pl_choose(id);
        let tracks = self.pl_tracks(id);
        let mut items = Vec::new();
        if !tracks.is_empty() { items.extend([("Play", Act::Play), ("Play next", Act::PlayNext), ("Add to queue", Act::Queue)]); }
        if matches!(self.kind_of(id), Kind::User | Kind::Search(_)) { items.extend([("Rename", Act::Rename), ("Delete", Act::Delete)]); }
        if items.is_empty() { return false; }
        self.pl.sub = false; self.pl.ctx_row = None; self.pl.ctx_pl = Some(id);
        self.ctx = Some(CtxMenu { x, y, items, tracks, album: 0, whole: true, qi: None });
        true
    }
    /// Play on a single row of a playlist plays the playlist from it (elsewhere, its album).
    pub(crate) fn pl_single(&self, t: u64) -> Click { match self.pl.ctx_row { Some((rt, i)) if rt == t => Click::Track(t, i, LIST), _ => Click::Track(t, 0, 0) } }
    pub(crate) fn pl_act(&mut self, a: Act, mut m: CtxMenu) {
        match a {
            Act::AddTo => { self.ctx = Some(m); self.pl.sub = true; }
            Act::Unlist => { let s: HashSet<u64> = m.tracks.iter().copied().collect(); self.pl_remove(&s); }
            Act::Rename => {
                if let Some(id) = self.pl.ctx_pl { let name = self.pl_all().iter().find(|r| r.id == id).map(|r| r.name.clone()).unwrap_or_default(); self.start_edit(Target::Rename(id), &name); }
            }
            Act::Delete => {
                // asked once more in place (nothing to undo a delete with)
                match m.items.iter().position(|i| i.1 == Act::Delete) {
                    Some(k) if m.items[k].0 == "Delete" => { m.items[k].0 = "Click again to delete"; self.ctx = Some(m); }
                    _ => { if let Some(id) = self.pl.ctx_pl { self.pl_delete(id); } }
                }
            }
            _ => {}
        }
    }
    /// The submenu's place beside the menu (left of it when there's no room on the right) and its rows: "New
    /// playlist…" then the playlists, as many as the window holds.
    fn sub_geo(&self, mx: f32, my: f32, rows: &[(usize, f32)]) -> Option<(f32, f32, Vec<(usize, f32)>, f32)> {
        if !(self.pl.sub || self.pl.test_sub) { return None; }
        let m = self.ctx.as_ref()?;
        let ai = m.items.iter().position(|i| i.1 == Act::AddTo)?;
        let ry = rows.iter().find(|r| r.0 == ai)?.1;
        let n = self.pl_targets().len();
        let fit = (((self.h - BAR - Self::CTX_SHADOW - TOP - 12.0 - 12.0 - ITEM_H - 7.0) / ITEM_H).floor().max(0.0)) as usize;
        let n = n.min(fit);
        let mut v = vec![(0usize, 6.0f32)];
        for j in 0..n { v.push((j + 1, 6.0 + ITEM_H + 7.0 + j as f32 * ITEM_H)); }
        let hh = 6.0 + ITEM_H + if n > 0 { 7.0 + n as f32 * ITEM_H } else { 0.0 } + 6.0;
        let sw = self.sub_w();
        let x = if mx + CTX_W - 2.0 + sw <= self.w - 6.0 { mx + CTX_W - 2.0 } else { (mx - sw + 2.0).max(6.0) };
        let y = (my + ry - 6.0).min(self.h - BAR - Self::CTX_SHADOW - hh).max(TOP);
        Some((x, y, v, hh))
    }
    /// The playlists tracks can be added to (the user's own and imports).
    fn pl_targets(&self) -> Vec<PlRow> { self.pl_all().iter().filter(|r| r.kind == Kind::User).cloned().collect() }
    /// The submenu's width: wide enough for its longest name, within reason.
    fn sub_w(&self) -> f32 {
        let widest = self.pl_targets().iter().map(|r| unsafe { self.text_w(&w16(&r.name), F_BODY) }).fold(0.0f32, f32::max);
        (widest + 38.0).clamp(SUB_W, SUB_MAX)
    }
    pub(crate) fn pl_sub_at(&self, mx: f32, my: f32, rows: &[(usize, f32)], x: f32, y: f32) -> Option<usize> {
        let (sx, sy, v, _) = self.sub_geo(mx, my, rows)?;
        if !(sx + 6.0..sx + self.sub_w() - 6.0).contains(&x) { return None; }
        v.into_iter().find_map(|(j, ry)| (y >= sy + ry && y < sy + ry + ITEM_H).then_some(j))
    }
    /// After the menu's own rows: the arrow on "Add to playlist" and, while it's open, the submenu.
    pub(crate) unsafe fn draw_pl_sub(&mut self, texts: &mut Vec<Text>, mx: f32, my: f32, rows: &[(usize, f32)]) {
        let Some(ai) = self.ctx.as_ref().and_then(|m| m.items.iter().position(|i| i.1 == Act::AddTo)) else { return };
        // it opens on hovering its item and closes on hovering another of the menu's (the bench's look: a playlist lit)
        if self.pl.test_sub { self.hot = Hot::Ctx(SUB + 1); }
        if let Hot::Ctx(h) = self.hot { if h == ai { self.pl.sub = true; } else if h < SUB { self.pl.sub = false; } }
        let Some(&(_, ry)) = rows.iter().find(|r| r.0 == ai) else { return };
        let open = self.pl.sub || self.pl.test_sub;
        if open && self.hot != Hot::Ctx(ai) { self.rrect(mx + 6.0, my + ry, mx + CTX_W - 6.0, my + ry + ITEM_H, 5.0, 0x2a2a2a, 255); }
        self.icon(&ics().more, mx + CTX_W - 26.0, my + ry + 11.0, 10.0, T2);
        self.flush(texts); // the menu's names first: the submenu may lie over its edge
        let Some((x, y, v, hh)) = self.sub_geo(mx, my, rows) else { return };
        let sw = self.sub_w();
        for k in (1..=4).rev() {
            let e = k as f32 * 3.0;
            self.rrect(x - e * 0.5, y - e * 0.3 + 6.0, x + sw + e * 0.5, y + hh + e + 4.0, 7.0 + e, 0x000000, 26);
        }
        self.rrect(x, y, x + sw, y + hh, 7.0, 0x1d1d1d, 255);
        let all = self.pl_targets();
        for (j, r) in v {
            let iy = y + r;
            self.hit((x + 6.0, iy, sw - 12.0, ITEM_H), Click::CtxItem(SUB + j));
            let editing = j == 0 && self.pl.edit.as_ref().is_some_and(|e| e.target == Target::Menu);
            if editing {
                self.rrect(x + 8.0, iy + 2.0, x + sw - 8.0, iy + ITEM_H - 2.0, 5.0, 0x2c2c2c, 255);
                self.field(texts, x + 18.0, iy, x + sw - 18.0, ITEM_H, F_BODY);
                continue;
            }
            if self.hot == Hot::Ctx(SUB + j) { self.rrect(x + 6.0, iy, x + sw - 6.0, iy + ITEM_H, 5.0, 0x2a2a2a, 255); }
            let name = if j == 0 { w16("New playlist…") } else { self.fit_middle(&all[j - 1].name, F_BODY, sw - 38.0) };
            texts.push(Text { s: name, font: F_BODY, r: (x + 18.0, iy, x + sw - 18.0, iy + ITEM_H), color: T1, right: false, spacing: false });
        }
    }
    /// The name being typed, in [l, r) at y (h tall): its text (all of it lit when chosen whole) and the caret.
    unsafe fn field(&mut self, texts: &mut Vec<Text>, l: f32, y: f32, r: f32, h: f32, font: usize) {
        let Some(e) = &self.pl.edit else { return };
        let (text, caret, sel_all, on) = (e.text.clone(), e.caret.min(e.text.len()), e.sel_all, Self::caret_on(e));
        let tw = self.text_w(&text, font);
        let fh = if font == F_BODY { 9.0 } else { 15.0 };
        let cy = y + h / 2.0;
        if sel_all && !text.is_empty() { self.rect(l - 1.0, cy - fh, (l + tw + 1.0).min(r), cy + fh, 0x3a3a3a); }
        if !sel_all && on { let cx = (l + self.text_w(&text[..caret], font)).min(r - 1.0); self.rect(cx, cy - fh + 1.0, cx + 1.0, cy + fh - 1.0, T1); }
        texts.push(Text { s: text, font, r: (l, y, r, y + h), color: T1, right: false, spacing: false });
    }
    /// A click on one of the submenu's rows: name a new playlist (typed in place), or add to one.
    pub(crate) fn pl_sub_click(&mut self, j: usize) {
        if j == 0 {
            if self.pl.edit.is_none() { let n = self.fresh_name(); self.start_edit(Target::Menu, &n); }
            return;
        }
        let Some(id) = self.pl_targets().get(j - 1).map(|r| r.id) else { return };
        if let Some(m) = self.ctx.take() { self.pl_append(id, &m.tracks); }
        self.pl.sub = false;
    }

    // ---------- the page

    /// The files the last scan couldn't read: their names, folders and why, so they can be found and fixed.
    unsafe fn pl_unreadable(&mut self, texts: &mut Vec<Text>, x0: f32, cw: f32, bottom: f32, ix: f32, iw: f32) {
        let probs = self.lib.problems();
        let n = probs.len() as u64;
        let rows_top = PL_HEAD;
        let step = self.fx(ROW_TRK);
        self.scroller(Region::Main, x0, rows_top, cw - x0, bottom - rows_top, n as Fx * step + self.fx(16.0));
        let v = self.view(Region::Main, rows_top, bottom);
        let (tx0, tx1) = (x0 + TABLE_L, cw - TABLE_R);
        let cols = Self::columns(tx0, tx1, &[(1.6, true, false), (2.2, true, false), (120.0, false, false)]);
        let (first, last) = self.rows_visible(&v, 0, step, n);
        for i in first..last {
            let (p, why) = &probs[i as usize];
            let y = v.y(i as Fx * step);
            let path = Path::new(p);
            let cells = vec![(w16(&path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()), T1), (w16(&path.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()), T2), (w16(why), T2)];
            self.table_row(&cols, tx0, tx1, y, rows_top, bottom, false, false, cells, texts);
        }
        self.text_clip = Some((rows_top, bottom));
        self.flush(texts);
        self.text_clip = Some((TOP, bottom));
        texts.push(Text { s: w16("Unreadable files"), font: F_ARTIST, r: (ix, HEAD_Y, ix + iw, HEAD_Y + 34.0), color: T1, right: false, spacing: false });
        texts.push(Text { s: w16(&format!("Library health · {} file{} the last scan couldn't read · fix or remove them, then rescan", thousands(n), if n == 1 { "" } else { "s" })), font: F_BODY, r: (ix, HEAD_Y + 36.0, ix + iw, HEAD_Y + 56.0), color: T2, right: false, spacing: false });
        self.table_header(&cols, &["File", "Folder", "Problem"], tx0, tx1, HEAD_Y + 70.0, texts);
    }

    pub(crate) unsafe fn page_playlists(&mut self, texts: &mut Vec<Text>) {
        self.pl_ready();
        let (cw, bottom) = (self.content_w(), self.h - BAR);
        let entries = self.pl_entries();
        let cur = self.pl_cur();
        if self.pl.edit.as_ref().is_some_and(|e| e.target == Target::Rename(u64::MAX)) {
            // the bench's look at renaming (RT_PLRENAME): the playlist on show, its name chosen whole
            if let Some(c) = &cur { self.pl.edit = None; self.start_edit(Target::Rename(c.id), &c.name.clone()); }
        }
        // the list: "New playlist" first, then the playlists, on the Artists tab's darker surface
        self.rect(0.0, TOP, LIST_W, bottom, 0x111111);
        let (y0, step) = (self.fx(10.0), self.fx(ROW_LIST));
        // arriving on the tab (the list's place is shared with the Artists tab's): the chosen playlist in view
        if std::mem::take(&mut self.list_reveal) { if let Some(c) = &cur { self.pl_reveal(c.id); } }
        let n = entries.len() as u64;
        self.scroller(Region::List, 0.0, TOP, LIST_W, bottom - TOP, y0 + n as Fx * step + self.fx(40.0));
        let v = self.view(Region::List, TOP, bottom);
        let (first, last) = self.rows_visible(&v, y0, step, n);
        let ic = ics();
        for k in first..last {
            let y = v.y(y0 + k as Fx * step);
            if y + ROW_LIST <= TOP || y >= bottom { continue; }
            let r = match &entries[k as usize] {
                Entry::Head(t) => {
                    // a section's name, small and quiet, sitting low in its row
                    if v.inside(y, y + ROW_LIST) { texts.push(Text { s: w16(t), font: F_CAPS, r: (18.0, y + 10.0, LIST_W - 18.0, y + ROW_LIST), color: T3, right: false, spacing: true }); }
                    continue;
                }
                Entry::New => {
                    self.hit((4.0, y.max(TOP), LIST_W - 4.0, ROW_LIST), Click::Pl(PlClick::New));
                    if v.inside(y, y + ROW_LIST) {
                        self.page_icon(&ic.plus, 17.0, y + 9.0, 16.0, T2);
                        texts.push(Text { s: w16("New playlist"), font: F_BODY, r: (46.0, y, LIST_W - 18.0, y + ROW_LIST), color: T2, right: false, spacing: false });
                    }
                    continue;
                }
                Entry::Pl(r) => r,
            };
            let on = cur.as_ref().map(|c| c.id) == Some(r.id);
            if on {
                // the chosen row is the page's own surface, running into the page (rounded on the left only)
                self.rect(9.0, y.max(TOP), LIST_W, (y + ROW_LIST).min(bottom), PAGE);
                if v.inside(y, y + ROW_LIST) { self.rrect(4.0, y, 16.0, y + ROW_LIST, 5.0, PAGE, 255); }
            }
            self.hit((4.0, y.max(TOP), LIST_W - 4.0, ROW_LIST), Click::Pl(PlClick::Row(r.id)));
            if !v.inside(y, y + ROW_LIST) { continue; }
            let icon = match &r.kind {
                Kind::Smart(Smart::RecentlyAdded) => &ic.added, Kind::Smart(Smart::MostPlayed) => &ic.most, Kind::Smart(Smart::RecentlyPlayed) => &ic.recent,
                Kind::Smart(Smart::NeverPlayed) => &ic.never, Kind::Smart(Smart::Loved) => &ic.heart, Kind::Smart(Smart::TopRated) => &ic.star,
                Kind::Smart(_) | Kind::Unreadable => &ic.warn, Kind::Search(_) => &ic.search, Kind::User => &ic.list,
            };
            self.page_icon(icon, 17.0, y + 9.0, 16.0, if on { T2 } else { T3 });
            let count = w16(&thousands(r.n));
            let cw_ = self.text_w(&count, F_SMALL);
            texts.push(Text { s: count, font: F_SMALL, r: (LIST_W - 18.0 - cw_ - 4.0, y, LIST_W - 18.0, y + ROW_LIST), color: if on { T2 } else { T3 }, right: true, spacing: false });
            let name = self.fit_middle(&r.name, F_BODY, LIST_W - 18.0 - cw_ - 10.0 - 46.0 - 2.0);
            texts.push(Text { s: name, font: F_BODY, r: (46.0, y, LIST_W - 18.0 - cw_ - 10.0, y + ROW_LIST), color: T1, right: false, spacing: false });
        }
        self.flush(texts); // the list's names before the table's clip
        let (x0, dw) = (LIST_W, cw - LIST_W);
        let (ix, iw) = (x0 + PAD, dw - 2.0 * PAD);
        let Some(cur) = cur else {
            if !self.query.is_empty() { self.empty(texts, ix, TOP + GRID_TOP, iw, "playlists"); return; }
            // nothing yet: one calm line of what to do, centred in the page
            let cx = x0 + dw / 2.0;
            let cy = TOP + (bottom - TOP) * 0.36;
            let (a, b) = (w16("No playlists yet"), w16("Start one with New playlist, or right-click any track and choose Add to playlist."));
            let (aw, bw) = (self.text_w(&a, F_SIDE_H), self.text_w(&b, F_BODY));
            texts.push(Text { s: a, font: F_SIDE_H, r: (cx - aw / 2.0 - 1.0, cy, cx + aw / 2.0 + 1.0, cy + 22.0), color: T1, right: false, spacing: false });
            texts.push(Text { s: b, font: F_BODY, r: ((cx - bw / 2.0 - 1.0).max(ix), cy + 28.0, (cx + bw / 2.0 + 1.0).min(ix + iw), cy + 48.0), color: T2, right: false, spacing: false });
            return;
        };
        if cur.kind == Kind::Unreadable { self.pl_unreadable(texts, x0, cw, bottom, ix, iw); return; }
        // the table: the Tracks tab's, under the playlist's name
        let rows_top = PL_HEAD;
        let n = cur.n;
        let step = self.fx(ROW_TRK);
        if let Some(r) = self.goto_row.take() { self.jump(Region::Main, r.min(n.saturating_sub(1)) as Fx * step); }
        // a little room after the last row (none needed when they all fit: no scrollbar for a short playlist)
        self.scroller(Region::Main, x0, rows_top, dw, bottom - rows_top, n as Fx * step + self.fx(16.0));
        let v = self.view(Region::Main, rows_top, bottom);
        let (tx0, tx1) = (x0 + TABLE_L, cw - TABLE_R);
        let cols = Self::columns(tx0, tx1, &[(2.0, true, false), (1.2, true, false), (1.5, true, false), (48.0, false, true), (64.0, false, false)]);
        let (first, last) = self.rows_visible(&v, 0, step, n);
        let playing = self.cur();
        for (k, t) in self.pl_range(&cur, first, last).into_iter().enumerate() {
            let i = first + k as u64;
            let y = v.y(i as Fx * step);
            self.hit((tx0 - 30.0, y.max(rows_top), tx1 - tx0 + 42.0, ROW_TRK), Click::Track(t, i, LIST));
            let tr = self.lib.track(t);
            let album = self.lib.album(tr.album).title.clone();
            let cells = vec![(w16(&tr.title), T1), (w16(&tr.artist), T2), (w16(&album), T2), (w16(&fmt_time(tr.secs)), T2), (w16(&tr.format), T2)];
            let sel = self.selected.contains(&t);
            self.table_row(&cols, tx0, tx1, y, rows_top, bottom, sel, t == playing, cells, texts);
        }
        // rows being dragged: a line in the gap they'd drop into
        if let Some(to) = self.pl.drag.as_ref().filter(|d| d.moved).and_then(|d| d.to) {
            let y = v.y(to as Fx * step);
            if y >= rows_top - 1.0 && y <= bottom + 1.0 { self.rect(tx0 - 30.0, (y - 1.0).max(rows_top), tx1 + 12.0, (y + 1.0).min(bottom), T2); }
        }
        if n == 0 {
            let why = match &cur.kind {
                Kind::Smart(Smart::MostPlayed | Smart::RecentlyPlayed) => "Nothing played yet: songs show up here once you've heard them.",
                Kind::Smart(Smart::Loved) => "No loved songs yet: click the heart in the play bar.",
                Kind::Smart(Smart::TopRated) => "No songs rated 4 stars or more yet.",
                Kind::Smart(_) => "Nothing here.",
                Kind::Search(_) => "Nothing in the library matches this search right now.",
                _ => "This playlist is empty. Right-click any track and choose Add to playlist.",
            };
            texts.push(Text { s: w16(why), font: F_BODY, r: (tx0, rows_top + 6.0, tx1, rows_top + 28.0), color: T2, right: false, spacing: false });
        }
        // the rows slide under the header; it is drawn over them
        self.text_clip = Some((rows_top, bottom));
        self.flush(texts);
        self.text_clip = Some((TOP, bottom));
        // the name (or the field it's being renamed in), play beside it, then what's in it
        let renaming = self.pl.edit.as_ref().is_some_and(|e| e.target == Target::Rename(cur.id));
        let nx = if renaming {
            let tw = self.pl.edit.as_ref().map(|e| e.text.clone()).map(|t| self.text_w(&t, F_ARTIST)).unwrap_or(0.0);
            let fw = (tw + 28.0).max(300.0).min(iw - 40.0);
            self.rrect(ix - 10.0, HEAD_Y - 1.0, ix + fw, HEAD_Y + 35.0, 5.0, 0x1c1c1c, 255);
            self.hit((ix - 10.0, HEAD_Y - 1.0, fw + 10.0, 36.0), Click::Pl(PlClick::Field));
            self.field(texts, ix, HEAD_Y, ix + fw - 12.0, 34.0, F_ARTIST);
            ix + fw
        } else {
            let name = w16(&cur.name);
            let nw = self.text_w(&name, F_ARTIST).min(iw - 40.0);
            texts.push(Text { s: name, font: F_ARTIST, r: (ix, HEAD_Y, ix + nw + 2.0, HEAD_Y + 34.0), color: T1, right: false, spacing: false });
            ix + nw
        };
        if n > 0 {
            self.page_icon(&self.ic.play_fill, nx + 12.0, HEAD_Y + 8.0, 18.0, ICON_STRONG);
            self.hit((nx + 9.0, HEAD_Y + 5.0, 24.0, 24.0), Click::Pl(PlClick::Play));
        }
        let mut line = vec![if n == 0 { "No tracks".to_string() } else { format!("{} track{} · {}", thousands(n), if n == 1 { "" } else { "s" }, fmt_long(self.pl_secs(cur.id) as f32)) }];
        match &cur.kind {
            Kind::Smart(s) if s.health() => line.insert(0, "Library health".into()),
            Kind::Smart(_) => line.insert(0, "Smart list".into()),
            Kind::Search(q) => line.insert(0, format!("Saved search \u{201c}{q}\u{201d}")),
            _ => {}
        }
        if let Some(f) = Path::new(&cur.src).file_name() { line.push(format!("from {}", f.to_string_lossy())); }
        texts.push(Text { s: w16(&line.join(" · ")), font: F_BODY, r: (ix, HEAD_Y + 36.0, ix + iw, HEAD_Y + 56.0), color: T2, right: false, spacing: false });
        if n > 0 { self.table_header(&cols, &["Title", "Artist", "Album", "Time", "Format"], tx0, tx1, HEAD_Y + 70.0, texts); }
    }
}

// ---------- the scanner's part: .m3u files read, playlists carried over

/// A path as the library compares them: backslashes, lower case (Windows' file names ignore case).
fn key(p: &Path) -> String { p.to_string_lossy().replace('/', "\\").to_lowercase() }
/// "folder\file", the last two parts of a path (a playlist written on another drive or machine still finds them).
fn tail(k: &str) -> String { let mut it = k.rsplitn(3, '\\'); let f = it.next().unwrap_or(""); let d = it.next().unwrap_or(""); format!("{d}\\{f}") }

/// Every .m3u / .m3u8 under a folder, in name order (hidden "." folders are skipped, as the scan does).
fn find_m3u(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut items: Vec<(String, PathBuf, bool)> = rd.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path(), e.file_type().map(|t| t.is_dir()).unwrap_or(false))).collect();
    items.sort_by_key(|x| x.0.to_lowercase());
    for (name, p, is_dir) in items {
        if name.starts_with('.') { continue; }
        if is_dir { find_m3u(&p, out); }
        else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("m3u") || e.eq_ignore_ascii_case("m3u8")) { out.push(p); }
    }
}
/// The text of a playlist file: UTF-8 (with or without its mark), else Windows-1252 (what old .m3u files are in).
fn decode(b: &[u8]) -> String {
    let b = b.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(b);
    if let Ok(s) = std::str::from_utf8(b) { return s.to_string(); }
    const HI: [u16; 32] = [0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039, 0x152, 0x8d, 0x17d, 0x8f,
        0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178];
    let u: Vec<u16> = b.iter().map(|&c| if (0x80..0xa0).contains(&c) { HI[(c - 0x80) as usize] } else { c as u16 }).collect();
    String::from_utf16_lossy(&u)
}
fn percent(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) { out.push(v); i += 3; continue; }
        }
        out.push(b[i]); i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
/// One entry's file: absolute, relative to the playlist's folder, rooted on its drive, or a file:// URL; "." and ".."
/// worked out. None for what isn't a file (a stream's URL).
fn entry(line: &str, dir: &Path) -> Option<PathBuf> {
    let mut s = line.to_string();
    if let Some(r) = s.strip_prefix("file:///").or_else(|| s.strip_prefix("file://")) { s = percent(r); } else if s.contains("://") { return None; }
    let s = s.replace('/', "\\");
    let p = if s.starts_with("\\\\") || s.as_bytes().get(1) == Some(&b':') { PathBuf::from(&s) }
        else if let Some(r) = s.strip_prefix('\\') { dir.components().next().map(|c| PathBuf::from(c.as_os_str()).join("\\").join(r)).unwrap_or_else(|| PathBuf::from(&s)) }
        else { dir.join(&s) };
    let mut out = PathBuf::new();
    for c in p.components() {
        match c { Component::CurDir => {} Component::ParentDir => { out.pop(); } c => out.push(c.as_os_str()) }
    }
    Some(out)
}
/// The tracks of a playlist file that are in the library, in its order (#EXTINF and other # lines are its notes).
fn read_m3u(path: &Path, exact: &HashMap<String, u64>, tails: &HashMap<String, Option<u64>>) -> Vec<u64> {
    let Ok(b) = std::fs::read(path) else { return Vec::new() };
    let dir = path.parent().unwrap_or(Path::new(""));
    decode(&b).lines().map(|l| l.trim().trim_start_matches('\u{feff}')).filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| entry(l, dir)).filter_map(|p| { let k = key(&p); exact.get(&k).copied().or_else(|| tails.get(&tail(&k)).copied().flatten()) }).collect()
}

/// The scanner's step, inside its transaction on the new library: the user's playlists carried over from the old one
/// (tracks found again by file; those whose file is gone are dropped), and the music folders' .m3u files read again.
/// An imported playlist that was changed in Grovr is kept as it was changed, one that was deleted stays deleted, one
/// whose file is gone goes too (unless it was changed: then it is the user's own from now on). Playlist ids are kept,
/// so the one on show stays chosen.
pub(crate) fn carry(db: &Connection, old: Option<&Connection>, folders: &[PathBuf], tracks: &[(&Path, u64)]) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)?;
    let exact: HashMap<String, u64> = tracks.iter().map(|(p, i)| (key(p), *i)).collect();
    let mut tails: HashMap<String, Option<u64>> = HashMap::new();
    for (k, &i) in &exact { tails.entry(tail(k)).and_modify(|v| *v = None).or_insert(Some(i)); }
    struct Old { id: u64, name: String, created: i64, src: String, edited: bool, hidden: bool, paths: Vec<String> }
    let mut olds: Vec<Old> = Vec::new();
    if let Some(o) = old {
        let root: String = o.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0)).unwrap_or_default();
        if let Ok(mut st) = o.prepare("SELECT id, name, created, src, edited, hidden FROM playlists ORDER BY id") {
            olds = st.query_map([], |r| Ok(Old { id: r.get::<_, i64>(0)? as u64, name: r.get(1)?, created: r.get::<_, Option<i64>>(2)?.unwrap_or(0), src: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                edited: r.get::<_, i64>(4)? != 0, hidden: r.get::<_, i64>(5)? != 0, paths: Vec::new() })).map(|x| x.flatten().collect()).unwrap_or_default();
        }
        let at: HashMap<u64, usize> = olds.iter().enumerate().map(|(k, p)| (p.id, k)).collect();
        if let (Ok(mut st), Ok(mut tp)) = (o.prepare("SELECT playlist, ids FROM playlist_tracks ORDER BY playlist, chunk"), o.prepare("SELECT path FROM tracks WHERE id = ?1")) {
            let rows: Vec<(i64, Vec<u8>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map(|x| x.flatten().collect()).unwrap_or_default();
            let mut path: HashMap<u64, Option<String>> = HashMap::new();
            for (pl, b) in rows {
                let Some(&k) = at.get(&(pl as u64)) else { continue };
                let mut ids = Vec::new();
                unpack(&b, &mut ids);
                for t in ids {
                    let p = path.entry(t).or_insert_with(|| tp.query_row([t as i64], |r| r.get::<_, String>(0)).ok().map(|p| key(&Path::new(&root).join(p))));
                    if let Some(p) = p { olds[k].paths.push(p.clone()); }
                }
            }
        }
    }
    let mut found = Vec::new();
    for f in folders { find_m3u(f, &mut found); }
    let found: HashMap<String, PathBuf> = found.into_iter().map(|p| (key(&p), p)).collect();
    let stem = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    // (id, name, created, src, edited, hidden, tracks)
    let mut out: Vec<(u64, String, i64, String, bool, bool, Vec<u64>)> = Vec::new();
    let mut taken = HashSet::new();
    for o in olds {
        let mapped = |o: &Old| o.paths.iter().filter_map(|k| exact.get(k).copied()).collect::<Vec<u64>>();
        if o.src.is_empty() { let t = mapped(&o); out.push((o.id, o.name, o.created, String::new(), false, false, t)); continue; }
        if o.src.starts_with("search:") { if !o.hidden { out.push((o.id, o.name, o.created, o.src, false, false, Vec::new())); } continue; }
        let k = key(Path::new(&o.src));
        match found.get(&k) {
            Some(p) => {
                taken.insert(k);
                if o.hidden { out.push((o.id, o.name, o.created, o.src, o.edited, true, Vec::new())); }
                else if o.edited { let t = mapped(&o); out.push((o.id, o.name, o.created, o.src, true, false, t)); }
                else { let t = read_m3u(p, &exact, &tails); if !t.is_empty() { out.push((o.id, stem(p), o.created, o.src, false, false, t)); } }
            }
            None if o.edited && !o.hidden => { let t = mapped(&o); out.push((o.id, o.name, o.created, String::new(), false, false, t)); }
            None => {}
        }
    }
    let mut next = out.iter().map(|p| p.0 + 1).max().unwrap_or(1);
    let mut new: Vec<(&String, &PathBuf)> = found.iter().filter(|(k, _)| !taken.contains(*k)).collect();
    new.sort_by_key(|(k, _)| (*k).clone());
    for (_, p) in new {
        // a playlist none of whose files are in the library isn't one
        let t = read_m3u(p, &exact, &tails);
        if t.is_empty() { continue; }
        out.push((next, stem(p), now(), p.to_string_lossy().into_owned(), false, false, t));
        next += 1;
    }
    let mut sp = db.prepare("INSERT INTO playlists(id, name, created, src, edited, hidden) VALUES(?1, ?2, ?3, ?4, ?5, ?6)")?;
    for (id, name, created, src, edited, hidden, t) in &out {
        sp.execute(params![*id as i64, name, created, src, *edited as i64, *hidden as i64])?;
        put(db, *id, 0, t)?;
    }
    Ok(())
}
